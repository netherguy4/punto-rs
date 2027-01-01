//! Канал от агента сессии к демону: Unix-сокет, по которому идут только
//! раскладка, класс активного окна и вид поля ввода. Обратно демон ничего не отправляет.
//!
//! Владельца соединения сообщает ядро (`SO_PEERCRED`). Демон принимает агента
//! только от владельца активной сессии logind.

use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{
            fs::{FileTypeExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
    thread,
    time::{Duration, SystemTime},
};

use crate::{
    daemon::Message,
    engine::{AgentState, DeviceEvent},
    field::Field,
    layout::Lang,
    session::SessionGuard,
};

/// Сокет демона в каталоге, который создаёт systemd для сервиса.
pub const SOCKET: &str = "/run/punto-rs/agent.sock";
const GREETING: &str = "punto-rs-agent 1";
const MAX_LINE: usize = 256;
const MAX_CLASS: usize = 128;
const POLL: Duration = Duration::from_millis(200);

#[derive(Debug, PartialEq, Eq)]
enum Update {
    Layout(Option<Lang>),
    Window(Option<String>),
    Field(Field),
}

fn parse(line: &str) -> Option<Update> {
    let (command, value) = line.split_once(' ')?;
    match (command, value) {
        ("layout", "en") => Some(Update::Layout(Some(Lang::En))),
        ("layout", "ru") => Some(Update::Layout(Some(Lang::Ru))),
        ("layout", "none") => Some(Update::Layout(None)),
        ("field", "text") => Some(Update::Field(Field::Text)),
        ("field", "password") => Some(Update::Field(Field::Password)),
        ("field", "unknown") => Some(Update::Field(Field::Unknown)),
        ("window", class) if class.len() <= MAX_CLASS && !class.chars().any(char::is_control) => {
            Some(Update::Window(
                (!class.is_empty()).then(|| class.to_lowercase()),
            ))
        }
        _ => None,
    }
}

/// Сторона агента.
pub struct Link(UnixStream);

impl Link {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_nonblocking(true)?;
        let mut link = Self(stream);
        link.send(GREETING)?;
        Ok(link)
    }

    fn send(&mut self, line: &str) -> io::Result<()> {
        self.0.write_all(format!("{line}\n").as_bytes())
    }

    pub fn layout(&mut self, layout: Option<Lang>) -> io::Result<()> {
        self.send(match layout {
            Some(Lang::En) => "layout en",
            Some(Lang::Ru) => "layout ru",
            None => "layout none",
        })
    }

    pub fn field(&mut self, field: Field) -> io::Result<()> {
        self.send(match field {
            Field::Unknown => "field unknown",
            Field::Text => "field text",
            Field::Password => "field password",
        })
    }

    /// Сообщает об активации окна. Управляющие символы из класса убираются,
    /// слишком длинный класс обрезается.
    pub fn window(&mut self, class: &str) -> io::Result<()> {
        let mut clean: String = class.chars().filter(|ch| !ch.is_control()).collect();
        while clean.len() > MAX_CLASS {
            clean.pop();
        }
        self.send(&format!("window {clean}"))
    }

    /// Ошибка, если демон закрыл соединение.
    pub fn check(&mut self) -> io::Result<()> {
        match self.0.read(&mut [0; 1]) {
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(err) => Err(err),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "демон закрыл соединение",
            )),
        }
    }
}

struct Peer {
    stream: UnixStream,
    greeted: bool,
    pending: Vec<u8>,
    state: AgentState,
}

impl Peer {
    fn read(&mut self) -> io::Result<bool> {
        let before = self.state.clone();
        let mut chunk = [0; 512];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(count) => self.pending.extend_from_slice(&chunk[..count]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
            self.consume()?;
        }
        Ok(self.state != before)
    }

    fn consume(&mut self) -> io::Result<()> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "нарушен протокол агента");
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            if end > MAX_LINE {
                return Err(invalid());
            }
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = std::str::from_utf8(&line[..end]).map_err(|_| invalid())?;
            if !self.greeted {
                if line != GREETING {
                    return Err(invalid());
                }
                self.greeted = true;
                continue;
            }
            match parse(line).ok_or_else(invalid)? {
                Update::Layout(layout) => self.state.layout = layout,
                Update::Field(field) => self.state.field = field,
                Update::Window(window) => {
                    self.state.window = window;
                    self.state.focus += 1;
                }
            }
        }
        if self.pending.len() > MAX_LINE {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Создаёт сокет, доступный для подключения всем: кому отвечать, решает
/// проверка владельца. Каталог открывается только на проход и чтение.
pub fn listen(path: &Path) -> io::Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
    if let Some(directory) = path.parent() {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o755))?;
    }
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.uid)
}

fn wait_readable(descriptors: &[RawFd]) -> io::Result<()> {
    let mut polled: Vec<libc::pollfd> = descriptors
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let result = unsafe {
        libc::poll(
            polled.as_mut_ptr(),
            polled.len() as libc::nfds_t,
            POLL.as_millis() as libc::c_int,
        )
    };
    if result < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

/// Принимает агента владельца активной сессии и передаёт его состояние в `tx`.
/// Новое подключение того же пользователя заменяет прежнее.
pub fn serve(
    listener: &UnixListener,
    tx: &SyncSender<Message>,
    guard: &SessionGuard,
    stopped: &AtomicBool,
) -> io::Result<()> {
    let send = |state| {
        tx.send(Message {
            generation: guard.context().generation,
            event: DeviceEvent::Agent(state),
            at: SystemTime::now(),
        })
        .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    };
    let mut peer: Option<Peer> = None;
    let mut focus = 0;
    while !stopped.load(Ordering::Relaxed) {
        let mut descriptors = vec![listener.as_raw_fd()];
        descriptors.extend(peer.iter().map(|peer| peer.stream.as_raw_fd()));
        wait_readable(&descriptors)?;
        match listener.accept() {
            Ok((stream, _)) => {
                let owner = guard.context().session.and_then(|session| session.uid);
                let uid = peer_uid(&stream)?;
                if owner == Some(uid) {
                    stream.set_nonblocking(true)?;
                    if peer.is_some() {
                        send(None)?;
                    }
                    peer = Some(Peer {
                        stream,
                        greeted: false,
                        pending: Vec::new(),
                        state: AgentState {
                            uid,
                            layout: None,
                            window: None,
                            focus,
                            field: Field::Unknown,
                        },
                    });
                    eprintln!("punto-rs: агент сессии подключён");
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                ) => {}
            Err(err) => {
                eprintln!("punto-rs: подключение агента не принято: {err}");
                thread::sleep(POLL);
            }
        }
        let Some(current) = &mut peer else {
            continue;
        };
        let result = current.read();
        focus = current.state.focus + 1;
        match result {
            Ok(true) => send(Some(current.state.clone()))?,
            Ok(false) => {}
            Err(err) => {
                eprintln!("punto-rs: агент сессии отключён: {err}");
                peer = None;
                send(None)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ActiveSession;
    use std::{
        path::PathBuf,
        sync::{
            mpsc::{self, Receiver},
            Arc,
        },
    };

    struct Server {
        directory: PathBuf,
        rx: Receiver<Message>,
        guard: SessionGuard,
        stopped: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    fn own_uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    fn session(uid: u32) -> Option<ActiveSession> {
        Some(ActiveSession {
            id: "s1".into(),
            uid: Some(uid),
        })
    }

    impl Server {
        fn start(name: &str, owner: Option<ActiveSession>) -> Self {
            let directory =
                std::env::temp_dir().join(format!("punto-link-{name}-{}", std::process::id()));
            fs::create_dir(&directory).unwrap();
            let listener = listen(&directory.join("agent.sock")).unwrap();
            let (tx, rx) = mpsc::sync_channel(64);
            let guard = SessionGuard::new(true);
            guard.set(owner);
            let stopped = Arc::new(AtomicBool::new(false));
            let thread = {
                let (guard, stopped) = (guard.clone(), stopped.clone());
                thread::spawn(move || serve(&listener, &tx, &guard, &stopped).unwrap())
            };
            Self {
                directory,
                rx,
                guard,
                stopped,
                thread: Some(thread),
            }
        }
        fn path(&self) -> PathBuf {
            self.directory.join("agent.sock")
        }
        fn next(&self) -> Option<AgentState> {
            match self.rx.recv_timeout(Duration::from_secs(5)).unwrap().event {
                DeviceEvent::Agent(state) => state,
                other => panic!("unexpected event: {other:?}"),
            }
        }
        fn until(&self, done: impl Fn(&AgentState) -> bool) -> AgentState {
            loop {
                if let Some(state) = self.next().filter(&done) {
                    return state;
                }
            }
        }
        fn quiet(&self) {
            assert!(self.rx.recv_timeout(Duration::from_millis(500)).is_err());
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            let result = self.thread.take().unwrap().join();
            fs::remove_dir_all(&self.directory).unwrap();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }

    fn closed(stream: &mut UnixStream) -> bool {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        match stream.read(&mut [0; 8]) {
            Ok(count) => count == 0,
            Err(err) => err.kind() == io::ErrorKind::ConnectionReset,
        }
    }

    #[test]
    fn owner_of_active_session_reports_layout_and_window() {
        let server = Server::start("owner", session(own_uid()));
        let mut link = Link::connect(&server.path()).unwrap();
        link.layout(Some(Lang::Ru)).unwrap();
        link.window("org.kde.Kate").unwrap();
        let state = server.until(|state| state.layout == Some(Lang::Ru) && state.window.is_some());
        assert_eq!(state.uid, own_uid());
        assert_eq!(state.window.as_deref(), Some("org.kde.kate"));
        link.window("org.kde.Kate").unwrap();
        let again = server.until(|_| true);
        assert!(again.focus > state.focus);
        link.check().unwrap();
        drop(link);
        assert_eq!(server.next(), None);
    }

    #[test]
    fn field_kind_is_unknown_until_reported_and_after_reconnect() {
        let server = Server::start("field", session(own_uid()));
        let mut link = Link::connect(&server.path()).unwrap();
        link.layout(Some(Lang::En)).unwrap();
        assert_eq!(server.until(|_| true).field, Field::Unknown);
        for field in [Field::Password, Field::Text, Field::Unknown, Field::Text] {
            link.field(field).unwrap();
            assert_eq!(server.until(|_| true).field, field);
        }
        let mut next = Link::connect(&server.path()).unwrap();
        next.layout(Some(Lang::En)).unwrap();
        assert_eq!(server.next(), None);
        assert_eq!(server.until(|_| true).field, Field::Unknown);
    }

    #[test]
    fn other_user_and_inactive_session_are_refused() {
        for (name, owner) in [("foreign", session(own_uid() + 1)), ("locked", None)] {
            let server = Server::start(name, owner);
            let mut stream = UnixStream::connect(server.path()).unwrap();
            let _ = stream.write_all(format!("{GREETING}\nlayout ru\n").as_bytes());
            assert!(closed(&mut stream), "{name}");
            server.quiet();
        }
    }

    #[test]
    fn unguarded_session_has_no_owner_and_accepts_nobody() {
        let server = Server::start("unguarded", Some(ActiveSession::unguarded()));
        let mut stream = UnixStream::connect(server.path()).unwrap();
        assert!(closed(&mut stream));
        server.quiet();
    }

    #[test]
    fn connection_survives_screen_lock() {
        let server = Server::start("lock", session(own_uid()));
        let mut link = Link::connect(&server.path()).unwrap();
        link.layout(Some(Lang::En)).unwrap();
        server.until(|state| state.layout == Some(Lang::En));
        server.guard.set(None);
        link.layout(Some(Lang::Ru)).unwrap();
        server.until(|state| state.layout == Some(Lang::Ru));
        link.check().unwrap();
    }

    #[test]
    fn new_agent_of_the_same_user_replaces_the_old_one() {
        let server = Server::start("replace", session(own_uid()));
        let mut first = Link::connect(&server.path()).unwrap();
        first.layout(Some(Lang::En)).unwrap();
        server.until(|state| state.layout == Some(Lang::En));
        let mut second = Link::connect(&server.path()).unwrap();
        second.layout(Some(Lang::Ru)).unwrap();
        server.until(|state| state.layout == Some(Lang::Ru));
        assert!(first.check().is_err());
        second.check().unwrap();
    }

    #[test]
    fn protocol_errors_close_the_connection() {
        let long = format!("{GREETING}\nwindow {}", "x".repeat(MAX_LINE * 3));
        for (index, text) in [
            "layout ru\n",
            "punto-rs-agent 2\n",
            "punto-rs-agent 1\nlayout de\n",
            "punto-rs-agent 1\nkeys ghbdtn\n",
            "punto-rs-agent 1\nfield ghbdtn\n",
            "punto-rs-agent 1\nwindow a\tb\n",
            &long,
        ]
        .iter()
        .enumerate()
        {
            let server = Server::start(&format!("protocol-{index}"), session(own_uid()));
            let mut stream = UnixStream::connect(server.path()).unwrap();
            let _ = stream.write_all(text.as_bytes());
            assert!(closed(&mut stream), "{index}");
            assert_eq!(server.next(), None);
        }
    }

    #[test]
    fn window_class_is_cleaned_before_sending() {
        let server = Server::start("clean", session(own_uid()));
        let mut link = Link::connect(&server.path()).unwrap();
        link.window(&format!("a\nlayout ru\n{}", "ы".repeat(200)))
            .unwrap();
        let state = server.until(|state| state.window.is_some());
        assert_eq!(state.layout, None);
        let class = state.window.unwrap();
        assert!(class.starts_with("alayout ru"));
        assert!(class.len() <= MAX_CLASS);
        link.window("").unwrap();
        assert_eq!(server.until(|_| true).window, None);
    }

    #[test]
    fn stale_socket_is_replaced_but_other_files_are_kept() {
        let directory = std::env::temp_dir().join(format!("punto-listen-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("agent.sock");
        drop(listen(&path).unwrap());
        let listener = listen(&path).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o666);
        assert_eq!(mode(&directory), 0o755);
        drop(listener);
        fs::remove_file(&path).unwrap();
        fs::write(&path, "data").unwrap();
        assert!(listen(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"data");
        fs::remove_dir_all(directory).unwrap();
    }
}
