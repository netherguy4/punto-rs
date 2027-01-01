//! Вид поля ввода в фокусе. Его знает только композитор: программы сообщают
//! KWin тип поля для экранной клавиатуры, а KWin передаёт его процессу,
//! выбранному в настройках как виртуальная клавиатура.
//!
//! Здесь ровно столько протокола Wayland, сколько нужно, чтобы прочитать тип
//! поля. Клавиши не запрашиваются. Текст вокруг курсора, который KWin присылает
//! вместе с типом, пропускается неразобранным и затирается в буфере чтения.
//!
//! Пометку «не запоминать» KWin до 6.6 включительно передаёт битом «строчные
//! буквы», а «только латиница» ставит и сам, когда программа ничего не
//! сообщила. Поэтому все три пометки без признака пароля значат «неизвестно».

use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::net::UnixStream,
    },
};

/// Что известно о поле ввода в фокусе.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Field {
    /// Программа не сообщила тип поля, это терминал или поле с пометкой «не запоминать».
    #[default]
    Unknown,
    /// Программа сообщила тип поля, и это не пароль.
    Text,
    /// Поле пароля или другое поле со скрытым вводом.
    Password,
}

const VARIABLE: &str = "WAYLAND_SOCKET";
const INTERFACE: &str = "zwp_input_method_v1";

const HEADER: usize = 8;
const MAX_MESSAGE: usize = 1024;

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const METHOD: u32 = 3;
const FIRST_SERVER_ID: u32 = 0xff00_0000;

const DISPLAY_GET_REGISTRY: u16 = 1;
const REGISTRY_BIND: u16 = 0;
const CONTEXT_DESTROY: u16 = 0;

const DISPLAY_ERROR: u16 = 0;
const REGISTRY_GLOBAL: u16 = 0;
const METHOD_ACTIVATE: u16 = 0;
const METHOD_DEACTIVATE: u16 = 1;
const CONTEXT_CONTENT_TYPE: u16 = 2;

const HINT_LOWERCASE: u32 = 0x8;
const HINT_HIDDEN: u32 = 0x40;
const HINT_SENSITIVE: u32 = 0x80;
const HINT_LATIN: u32 = 0x100;
const PURPOSE_PASSWORD: u32 = 8;
const PURPOSE_TERMINAL: u32 = 12;

const HINTS_UNSURE: u32 = HINT_SENSITIVE | HINT_LOWERCASE | HINT_LATIN;

fn classify(hint: u32, purpose: u32) -> Field {
    if purpose == PURPOSE_PASSWORD || hint & HINT_HIDDEN != 0 {
        Field::Password
    } else if purpose == PURPOSE_TERMINAL || hint & HINTS_UNSURE != 0 {
        Field::Unknown
    } else {
        Field::Text
    }
}

fn message(object: u32, opcode: u16, body: &[u8]) -> Vec<u8> {
    let size = (HEADER + body.len()) as u32;
    let mut bytes = object.to_ne_bytes().to_vec();
    bytes.extend((size << 16 | u32::from(opcode)).to_ne_bytes());
    bytes.extend(body);
    bytes
}

fn string(text: &str) -> Vec<u8> {
    let mut bytes = (text.len() as u32 + 1).to_ne_bytes().to_vec();
    bytes.extend(text.as_bytes());
    bytes.push(0);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

fn word(body: &[u8], index: usize) -> io::Result<u32> {
    body.get(index * 4..index * 4 + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_ne_bytes)
        .ok_or_else(invalid)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "нарушен протокол Wayland")
}

fn wanted(object: u32, opcode: u16) -> bool {
    match object {
        DISPLAY => opcode == DISPLAY_ERROR,
        REGISTRY => opcode == REGISTRY_GLOBAL,
        METHOD => true,
        _ => object >= FIRST_SERVER_ID && opcode == CONTEXT_CONTENT_TYPE,
    }
}

/// Соединение с KWin в роли виртуальной клавиатуры, которая ничего не вводит.
pub struct Watch {
    stream: UnixStream,
    partial: Vec<u8>,
    skip: usize,
    bound: bool,
    context: Option<u32>,
    field: Field,
}

impl Watch {
    /// Соединение, которое KWin передал при запуске; `None`, если агент
    /// запущен не им.
    pub fn inherited() -> io::Result<Option<Self>> {
        let Some(value) = std::env::var_os(VARIABLE) else {
            return Ok(None);
        };
        let fd: RawFd = value
            .to_str()
            .and_then(|value| value.parse().ok())
            .filter(|fd| *fd > libc::STDERR_FILENO)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, VARIABLE))?;
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Self::new(unsafe { UnixStream::from_raw_fd(fd) }).map(Some)
    }

    pub fn new(mut stream: UnixStream) -> io::Result<Self> {
        stream.write_all(&message(
            DISPLAY,
            DISPLAY_GET_REGISTRY,
            &REGISTRY.to_ne_bytes(),
        ))?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            partial: Vec::new(),
            skip: 0,
            bound: false,
            context: None,
            field: Field::Unknown,
        })
    }

    pub fn field(&self) -> Field {
        self.field
    }

    /// Разбирает всё, что уже пришло. `UnexpectedEof` означает, что KWin
    /// закрыл соединение.
    pub fn read(&mut self) -> io::Result<()> {
        self.receive().map_err(|err| match err.kind() {
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => {
                io::ErrorKind::UnexpectedEof.into()
            }
            _ => err,
        })
    }

    fn receive(&mut self) -> io::Result<()> {
        let mut chunk = [0; 4096];
        loop {
            let count = match self.stream.read(&mut chunk) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err),
            };
            let result = self.feed(&chunk[..count]);
            chunk.fill(0);
            std::hint::black_box(&chunk);
            result?;
        }
    }

    fn feed(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if self.skip > 0 {
                let count = self.skip.min(bytes.len());
                self.skip -= count;
                bytes = &bytes[count..];
                continue;
            }
            if self.partial.len() < HEADER {
                self.take(&mut bytes, HEADER);
                if self.partial.len() < HEADER {
                    return Ok(());
                }
            }
            let object = word(&self.partial, 0)?;
            let head = word(&self.partial, 1)?;
            let (size, opcode) = ((head >> 16) as usize, head as u16);
            if size < HEADER || size % 4 != 0 {
                return Err(invalid());
            }
            if !wanted(object, opcode) {
                self.partial.clear();
                self.skip = size - HEADER;
                continue;
            }
            if size > MAX_MESSAGE {
                return Err(invalid());
            }
            self.take(&mut bytes, size);
            if self.partial.len() == size {
                let message = std::mem::take(&mut self.partial);
                self.handle(object, opcode, &message[HEADER..])?;
            }
        }
        Ok(())
    }

    fn take(&mut self, bytes: &mut &[u8], size: usize) {
        let count = (size - self.partial.len()).min(bytes.len());
        self.partial.extend(&bytes[..count]);
        *bytes = &bytes[count..];
    }

    fn handle(&mut self, object: u32, opcode: u16, body: &[u8]) -> io::Result<()> {
        match (object, opcode) {
            (DISPLAY, DISPLAY_ERROR) => {
                return Err(io::Error::other("KWin отклонил запрос"));
            }
            (REGISTRY, REGISTRY_GLOBAL) => {
                let name = string(INTERFACE);
                if !self.bound && body.get(4..4 + name.len()) == Some(&name) {
                    self.bound = true;
                    let mut request = body[..4 + name.len()].to_vec();
                    request.extend(1_u32.to_ne_bytes());
                    request.extend(METHOD.to_ne_bytes());
                    self.send(&message(REGISTRY, REGISTRY_BIND, &request))?;
                }
            }
            (METHOD, METHOD_ACTIVATE) => {
                self.context = Some(word(body, 0)?);
                self.field = Field::Unknown;
            }
            (METHOD, METHOD_DEACTIVATE) => {
                let context = word(body, 0)?;
                if self.context == Some(context) {
                    self.context = None;
                    self.field = Field::Unknown;
                }
                self.send(&message(context, CONTEXT_DESTROY, &[]))?;
            }
            (context, CONTEXT_CONTENT_TYPE) if self.context == Some(context) => {
                self.field = classify(word(body, 0)?, word(body, 1)?);
            }
            _ => {}
        }
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)
    }
}

impl AsRawFd for Watch {
    fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// KWin глазами виртуальной клавиатуры.
    pub struct Kwin {
        pub stream: UnixStream,
    }

    impl Kwin {
        pub fn start() -> (Self, Watch) {
            let (stream, client) = UnixStream::pair().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            (Self { stream }, Watch::new(client).unwrap())
        }

        pub fn send(&mut self, object: u32, opcode: u16, body: &[u8]) {
            self.stream
                .write_all(&message(object, opcode, body))
                .unwrap();
        }

        pub fn expect(&mut self, object: u32, opcode: u16, body: &[u8]) {
            let expected = message(object, opcode, body);
            let mut received = vec![0; expected.len()];
            self.stream.read_exact(&mut received).unwrap();
            assert_eq!(received, expected);
        }

        pub fn announce(&mut self) {
            self.expect(DISPLAY, DISPLAY_GET_REGISTRY, &REGISTRY.to_ne_bytes());
            for (name, interface) in [(4, "wl_compositor"), (71, INTERFACE)] {
                self.send(
                    REGISTRY,
                    REGISTRY_GLOBAL,
                    &[&words(&[name]), &string(interface)[..], &words(&[1])].concat(),
                );
            }
        }

        pub fn expect_bind(&mut self) {
            let body = [&words(&[71]), &string(INTERFACE)[..], &words(&[1, METHOD])].concat();
            self.expect(REGISTRY, REGISTRY_BIND, &body);
        }

        pub fn activate(&mut self, context: u32) {
            self.send(METHOD, METHOD_ACTIVATE, &words(&[context]));
        }

        pub fn deactivate(&mut self, context: u32) {
            self.send(METHOD, METHOD_DEACTIVATE, &words(&[context]));
        }

        pub fn content(&mut self, context: u32, text: &str, hint: u32, purpose: u32) {
            let surrounding = [&string(text)[..], &words(&[0, 0])].concat();
            self.send(context, 0, &surrounding);
            self.send(context, CONTEXT_CONTENT_TYPE, &words(&[hint, purpose]));
            self.send(context, 4, &words(&[1]));
        }
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_ne_bytes())
            .collect()
    }

    pub const CONTEXT: u32 = FIRST_SERVER_ID;
    pub const PASSWORD: (u32, u32) = (HINT_HIDDEN | HINT_SENSITIVE, PURPOSE_PASSWORD);

    fn started() -> (Kwin, Watch) {
        let (mut kwin, mut watch) = Kwin::start();
        kwin.announce();
        watch.read().unwrap();
        kwin.expect_bind();
        (kwin, watch)
    }

    #[test]
    fn hints_reported_by_real_toolkits_through_kwin_6_6() {
        for (program, hint, purpose, field) in [
            ("Qt QLineEdit", 0x7, 0, Field::Text),
            ("Qt QTextEdit", 0x207, 0, Field::Text),
            ("GTK Entry, Firefox input", 0x0, 0, Field::Text),
            ("Firefox email", 0x0, 6, Field::Text),
            ("Qt EchoMode Password и NoEcho", 0x48, 0, Field::Password),
            ("GTK и Firefox password", 0x48, 8, Field::Password),
            ("GTK PIN", 0x48, 0, Field::Password),
            (
                "GTK и Firefox password, KWin новее 6.6",
                0xc0,
                8,
                Field::Password,
            ),
            ("Qt PasswordEchoOnEdit", 0x8, 0, Field::Unknown),
            (
                "приватный режим Chromium, KWin новее 6.6",
                0x80,
                0,
                Field::Unknown,
            ),
            ("KWin без сведений от программы", 0x100, 0, Field::Unknown),
            ("терминал", 0x0, 12, Field::Unknown),
        ] {
            assert_eq!(classify(hint, purpose), field, "{program}");
        }
    }

    #[test]
    fn follows_focus_between_fields() {
        let (mut kwin, mut watch) = started();
        assert_eq!(watch.field(), Field::Unknown);
        kwin.activate(CONTEXT);
        watch.read().unwrap();
        assert_eq!(watch.field(), Field::Unknown);
        kwin.content(CONTEXT, "привет", 0, 0);
        watch.read().unwrap();
        assert_eq!(watch.field(), Field::Text);
        kwin.content(CONTEXT, "", PASSWORD.0, PASSWORD.1);
        watch.read().unwrap();
        assert_eq!(watch.field(), Field::Password);
        kwin.deactivate(CONTEXT);
        watch.read().unwrap();
        assert_eq!(watch.field(), Field::Unknown);
        kwin.expect(CONTEXT, CONTEXT_DESTROY, &[]);
    }

    #[test]
    fn late_messages_of_an_old_context_are_ignored() {
        let (mut kwin, mut watch) = started();
        kwin.activate(CONTEXT);
        kwin.activate(CONTEXT + 1);
        kwin.content(CONTEXT + 1, "", PASSWORD.0, PASSWORD.1);
        kwin.content(CONTEXT, "", 0, 0);
        kwin.deactivate(CONTEXT);
        watch.read().unwrap();
        assert_eq!(watch.field(), Field::Password);
    }

    #[test]
    fn messages_split_at_any_byte_are_understood_and_text_is_not_kept() {
        let secret = "s3cret".repeat(2000);
        let (mut kwin, watch) = started();
        drop(watch);
        let (mut recorder, sink) = UnixStream::pair().unwrap();
        kwin.stream = sink;
        kwin.activate(CONTEXT);
        kwin.content(CONTEXT, &secret, PASSWORD.0, PASSWORD.1);
        drop(kwin);
        let mut bytes = Vec::new();
        recorder.read_to_end(&mut bytes).unwrap();
        for step in [1, 3, 7, 4096, bytes.len()] {
            let mut watch = started().1;
            for chunk in bytes.chunks(step) {
                watch.feed(chunk).unwrap();
                assert!(watch.partial.capacity() <= MAX_MESSAGE, "{step}");
                assert!(
                    !watch.partial.windows(4).any(|part| part == b"s3cr"),
                    "{step}"
                );
            }
            assert_eq!(watch.field(), Field::Password, "{step}");
        }
    }

    #[test]
    fn broken_or_closed_connection_is_an_error() {
        let (mut kwin, mut watch) = started();
        kwin.send(DISPLAY, DISPLAY_ERROR, &words(&[1, 0, 0]));
        assert!(watch.read().is_err());

        let (mut kwin, mut watch) = started();
        kwin.stream.write_all(&words(&[METHOD, 4 << 16])).unwrap();
        assert_eq!(watch.read().unwrap_err().kind(), io::ErrorKind::InvalidData);

        for unread in [false, true] {
            let (mut kwin, mut watch) = started();
            if unread {
                kwin.activate(CONTEXT);
                kwin.deactivate(CONTEXT);
                watch.read().unwrap();
            }
            drop(kwin);
            let error = watch.read().unwrap_err().kind();
            assert_eq!(error, io::ErrorKind::UnexpectedEof, "{unread}");
        }
    }
}
