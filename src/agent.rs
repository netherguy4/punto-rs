//! Агент сессии KDE Plasma: следит за раскладкой, активным окном и видом поля
//! ввода и передаёт демону только их. Клавиатуру агент не читает.

use std::{
    error::Error,
    ffi::CString,
    fs, io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use dbus::{
    blocking::{stdintf::org_freedesktop_dbus::RequestNameReply, Connection},
    channel::{Channel, MatchingReceiver, Sender},
    message::MatchRule,
    strings::ErrorName,
    Message,
};

use crate::{
    field::{Field, Watch},
    layout::Lang,
    link::Link,
};

const KEYBOARD: &str = "org.kde.keyboard";
const LAYOUTS: &str = "org.kde.KeyboardLayouts";
const KWIN: &str = "org.kde.KWin";
const SCRIPTING: &str = "org.kde.kwin.Scripting";
const PLUGIN: &str = "punto-rs-agent";
const NAME: &str = "io.github.netherguy4.PuntoRs";
const INTERFACE: &str = "io.github.netherguy4.PuntoRs.Agent";
const SCRIPT: &str = include_str!("agent/window.js");
const TIMEOUT: Duration = Duration::from_millis(500);
const TICK: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(1);
const SCRIPT_RETRY: Duration = Duration::from_secs(5);

type Failure = Box<dyn Error>;
type LayoutNames = (String, String, String);

fn lang_at(layouts: &[LayoutNames], index: u32) -> Option<Lang> {
    let names: Vec<&str> = layouts.iter().map(|(short, _, _)| short.as_str()).collect();
    if !matches!(names[..], ["us", "ru"] | ["ru", "us"]) {
        return None;
    }
    match *names.get(usize::try_from(index).ok()?)? {
        "us" => Some(Lang::En),
        _ => Some(Lang::Ru),
    }
}

/// Работает до `stopped`: при потере демона или D-Bus подключается заново.
/// `connect` открывает сессионную шину, `script` - путь для скрипта KWin.
/// `watch` - соединение от KWin; когда KWin его закрывает, работа закончена.
pub fn run(
    socket: &Path,
    script: &Path,
    connect: impl Fn() -> Result<Channel, dbus::Error>,
    watch: Option<Watch>,
    stopped: &AtomicBool,
) {
    let mut fields = Fields { watch, stopped };
    let mut last = None;
    while !stopped.load(Ordering::Relaxed) {
        let started = Instant::now();
        let error = connect()
            .map_err(Failure::from)
            .and_then(|mut channel| {
                channel.set_watch_enabled(true);
                follow(&channel.into(), socket, script, &mut fields, stopped)
            })
            .err()
            .map(|err| err.to_string());
        if started.elapsed() > SCRIPT_RETRY {
            last = None;
        }
        if error.is_some() && error != last {
            eprintln!(
                "punto-rs: агент ждёт демон и рабочий стол: {}",
                error.as_deref().unwrap_or_default()
            );
        }
        last = error;
        let deadline = Instant::now() + RETRY;
        while Instant::now() < deadline && !stopped.load(Ordering::Relaxed) {
            fields.read();
            thread::sleep(Duration::from_millis(50));
        }
    }
}

struct Fields<'a> {
    watch: Option<Watch>,
    stopped: &'a AtomicBool,
}

impl Fields<'_> {
    fn read(&mut self) -> Field {
        let Some(watch) = &mut self.watch else {
            return Field::Unknown;
        };
        match watch.read() {
            Ok(()) => watch.field(),
            Err(err) => {
                self.watch = None;
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    self.stopped.store(true, Ordering::Relaxed);
                } else {
                    eprintln!("punto-rs: вид поля ввода больше не известен: {err}");
                }
                Field::Unknown
            }
        }
    }

    fn fd(&self) -> Option<RawFd> {
        self.watch.as_ref().map(AsRawFd::as_raw_fd)
    }
}

fn wait(bus: &Connection, fields: &Fields) -> io::Result<()> {
    bus.channel().flush();
    let watch = bus.channel().watch();
    let polled = |fd, events| libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let mut descriptors = vec![polled(watch.fd, libc::POLLIN)];
    descriptors.extend(fields.fd().map(|fd| polled(fd, libc::POLLIN)));
    let result = unsafe {
        libc::poll(
            descriptors.as_mut_ptr(),
            descriptors.len() as libc::nfds_t,
            TICK.as_millis() as libc::c_int,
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

struct Windows<'a> {
    bus: &'a Connection,
    script: PathBuf,
    owner: Arc<Mutex<Option<String>>>,
    reload: Arc<AtomicBool>,
    due: Instant,
    warned: bool,
}

impl<'a> Windows<'a> {
    fn watch(
        bus: &'a Connection,
        script: &Path,
        events: mpsc::Sender<String>,
    ) -> Result<Self, Failure> {
        let owner = Arc::new(Mutex::new(None::<String>));
        let trusted = owner.clone();
        bus.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |call, bus| {
                let from_kwin = {
                    let trusted = trusted.lock().unwrap();
                    trusted.is_some() && call.sender().as_deref() == trusted.as_deref()
                };
                let _ = bus.send(answer(&call, from_kwin, &events));
                true
            }),
        );
        let reload = Arc::new(AtomicBool::new(true));
        let changed = reload.clone();
        let mut rule = MatchRule::new_signal("org.freedesktop.DBus", "NameOwnerChanged");
        rule.sender = Some("org.freedesktop.DBus".into());
        bus.add_match(rule, move |(name, _, _): (String, String, String), _, _| {
            if name == KWIN {
                changed.store(true, Ordering::Relaxed);
            }
            true
        })?;
        Ok(Self {
            bus,
            script: script.to_path_buf(),
            owner,
            reload,
            due: Instant::now(),
            warned: false,
        })
    }

    fn refresh(&mut self, link: &mut Link) -> Result<(), Failure> {
        if !self.reload.load(Ordering::Relaxed) || Instant::now() < self.due {
            return Ok(());
        }
        self.reload.store(false, Ordering::Relaxed);
        if let Err(err) = self.load() {
            *self.owner.lock().unwrap() = None;
            self.reload.store(true, Ordering::Relaxed);
            self.due = Instant::now() + SCRIPT_RETRY;
            link.window("")?;
            if !self.warned {
                self.warned = true;
                eprintln!("punto-rs: активное окно неизвестно: {err}");
            }
        }
        Ok(())
    }

    fn load(&self) -> Result<(), Failure> {
        let (owner,): (String,) = self
            .bus
            .with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", TIMEOUT)
            .method_call("org.freedesktop.DBus", "GetNameOwner", (KWIN,))?;
        *self.owner.lock().unwrap() = Some(owner);
        write_script(&self.script)?;
        let path = self.script.to_str().ok_or("путь скрипта не в UTF-8")?;
        let scripting = self.bus.with_proxy(KWIN, "/Scripting", TIMEOUT);
        let (_,): (bool,) = scripting.method_call(SCRIPTING, "unloadScript", (PLUGIN,))?;
        let (id,): (i32,) = scripting.method_call(SCRIPTING, "loadScript", (path, PLUGIN))?;
        if id < 0 {
            return Err("KWin не загрузил скрипт".into());
        }
        let () = self
            .bus
            .with_proxy(KWIN, format!("/Scripting/Script{id}"), TIMEOUT)
            .method_call("org.kde.kwin.Script", "run", ())?;
        Ok(())
    }
}

impl Drop for Windows<'_> {
    fn drop(&mut self) {
        if let Ok(call) = Message::new_method_call(KWIN, "/Scripting", SCRIPTING, "unloadScript") {
            let mut call = call.append1(PLUGIN);
            call.set_no_reply(true);
            let _ = self.bus.send(call);
            self.bus.channel().flush();
        }
        let _ = fs::remove_file(&self.script);
    }
}

fn write_script(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut file, SCRIPT.as_bytes())
}

fn answer(call: &Message, from_kwin: bool, events: &mpsc::Sender<String>) -> Message {
    let refuse = |name: &str, text: &str| {
        call.error(
            &ErrorName::from(format!("org.freedesktop.DBus.Error.{name}")),
            &CString::new(text).unwrap_or_default(),
        )
    };
    if call.interface().as_deref() != Some(INTERFACE)
        || call.member().as_deref() != Some("WindowActivated")
    {
        return refuse("UnknownMethod", "unknown method");
    }
    if !from_kwin {
        return refuse("AccessDenied", "only KWin may report windows");
    }
    match call.read1::<String>() {
        Ok(class) => {
            let _ = events.send(class);
            call.method_return()
        }
        Err(_) => refuse("InvalidArgs", "window class expected"),
    }
}

fn follow(
    bus: &Connection,
    socket: &Path,
    script: &Path,
    fields: &mut Fields,
    stopped: &AtomicBool,
) -> Result<(), Failure> {
    if !matches!(
        bus.request_name(NAME, false, false, true)?,
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
    ) {
        return Err("другой агент уже запущен".into());
    }
    let mut link = Link::connect(socket)
        .map_err(|err| format!("{}: {err}; включён ли auto-switch?", socket.display()))?;
    let (events, activated) = mpsc::channel();
    let mut windows = Windows::watch(bus, script, events)?;
    let changed = Arc::new(AtomicBool::new(true));
    for member in ["layoutChanged", "layoutListChanged"] {
        let changed = changed.clone();
        let mut rule = MatchRule::new_signal(LAYOUTS, member);
        rule.sender = Some(KEYBOARD.into());
        bus.add_match(rule, move |(): (), _, _| {
            changed.store(true, Ordering::Relaxed);
            true
        })?;
    }
    let keyboard = bus.with_proxy(KEYBOARD, "/Layouts", TIMEOUT);
    let mut reported = None;
    let mut field = Field::Unknown;
    while !stopped.load(Ordering::Relaxed) {
        let current = fields.read();
        if current != field {
            link.field(current)?;
            field = current;
        }
        link.check()?;
        if changed.swap(false, Ordering::Relaxed) {
            let (layouts,): (Vec<LayoutNames>,) =
                keyboard.method_call(LAYOUTS, "getLayoutsList", ())?;
            let (index,): (u32,) = keyboard.method_call(LAYOUTS, "getLayout", ())?;
            let layout = lang_at(&layouts, index);
            if reported != Some(layout) {
                link.layout(layout)?;
                reported = Some(layout);
            }
        }
        windows.refresh(&mut link)?;
        for class in activated.try_iter() {
            link.window(&class)?;
        }
        let mut idle = true;
        while bus.process(Duration::ZERO)? {
            idle = false;
        }
        if idle {
            wait(bus, fields)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engine::{AgentState, DeviceEvent},
        field::tests::{Kwin, CONTEXT, PASSWORD},
        link,
        session::{ActiveSession, SessionGuard},
    };
    use std::{
        io::BufRead,
        process::{Child, Command, Stdio},
        sync::mpsc::Receiver,
    };

    struct Bus {
        daemon: Child,
        address: String,
    }

    impl Bus {
        fn start() -> Self {
            let mut daemon = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon is required");
            let mut address = String::new();
            std::io::BufReader::new(daemon.stdout.take().unwrap())
                .read_line(&mut address)
                .unwrap();
            Self {
                daemon,
                address: address.trim().to_string(),
            }
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    fn open(address: &str) -> Result<Channel, dbus::Error> {
        let mut channel = Channel::open_private(address)?;
        channel.register()?;
        Ok(channel)
    }

    fn connect(address: &str) -> Result<Connection, dbus::Error> {
        open(address).map(Connection::from)
    }

    fn names(names: &[&str]) -> Vec<LayoutNames> {
        names
            .iter()
            .map(|name| ((*name).to_string(), String::new(), String::new()))
            .collect()
    }

    enum Action {
        Layout(&'static [&'static str], u32),
        Window(&'static str),
    }

    fn report_window(bus: &Connection, class: &str) {
        let call = Message::new_method_call(NAME, "/Agent", INTERFACE, "WindowActivated")
            .unwrap()
            .append1(class);
        bus.send(call).unwrap();
    }

    fn fake_plasma(
        address: &str,
        script: PathBuf,
        actions: Receiver<Action>,
        stopped: Arc<AtomicBool>,
    ) -> thread::JoinHandle<()> {
        let bus = connect(address).unwrap();
        bus.request_name(KEYBOARD, false, true, false).unwrap();
        bus.request_name(KWIN, false, true, false).unwrap();
        let state = Arc::new(Mutex::new((names(&["us", "ru"]), 0_u32)));
        let replies = state.clone();
        bus.start_receive(
            MatchRule::new_method_call(),
            Box::new(move |call, bus| {
                let (layouts, index) = replies.lock().unwrap().clone();
                let reply = call.method_return();
                let reply = match call.member().as_deref() {
                    Some("getLayoutsList") => reply.append1(layouts),
                    Some("getLayout") => reply.append1(index),
                    Some("unloadScript") => reply.append1(true),
                    Some("loadScript") => {
                        let (path, plugin): (String, String) = call.read2().unwrap();
                        assert_eq!(Path::new(&path), script);
                        assert_eq!(plugin, PLUGIN);
                        assert_eq!(fs::read_to_string(path).unwrap(), SCRIPT);
                        reply.append1(7_i32)
                    }
                    Some("run") => {
                        assert_eq!(call.path().as_deref(), Some("/Scripting/Script7"));
                        report_window(bus, "org.kde.konsole");
                        reply
                    }
                    _ => return true,
                };
                bus.send(reply).unwrap();
                true
            }),
        );
        thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match actions.try_recv() {
                    Ok(Action::Layout(list, index)) => {
                        *state.lock().unwrap() = (names(list), index);
                        let signal = Message::new_signal("/Layouts", LAYOUTS, "layoutChanged")
                            .unwrap()
                            .append1(index);
                        bus.send(signal).unwrap();
                    }
                    Ok(Action::Window(class)) => report_window(&bus, class),
                    Err(_) => {}
                }
                bus.process(Duration::from_millis(10)).unwrap();
            }
        })
    }

    fn until(rx: &Receiver<crate::daemon::Message>, done: impl Fn(&AgentState) -> bool) {
        loop {
            let message = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if matches!(&message.event, DeviceEvent::Agent(Some(state)) if done(state)) {
                return;
            }
        }
    }

    #[test]
    fn agent_reports_plasma_layout_and_window_to_the_daemon() {
        let directory = std::env::temp_dir().join(format!("punto-agent-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let socket = directory.join("agent.sock");
        let script = directory.join("window.js");
        let bus = Bus::start();
        let stopped = Arc::new(AtomicBool::new(false));
        let (actions, received) = mpsc::channel();
        let plasma = fake_plasma(&bus.address, script.clone(), received, stopped.clone());

        let (mut kwin, watch) = Kwin::start();
        kwin.announce();
        let listener = link::listen(&socket).unwrap();
        let guard = SessionGuard::new(true);
        guard.set(Some(ActiveSession {
            id: "s1".into(),
            uid: Some(unsafe { libc::geteuid() }),
        }));
        let (tx, rx) = mpsc::sync_channel(64);
        let server = {
            let stopped = stopped.clone();
            thread::spawn(move || link::serve(&listener, &tx, &guard, &stopped).unwrap())
        };
        let agent = {
            let (stopped, address) = (stopped.clone(), bus.address.clone());
            let (socket, script) = (socket.clone(), script.clone());
            thread::spawn(move || {
                run(&socket, &script, || open(&address), Some(watch), &stopped);
            })
        };

        until(&rx, |state| {
            state.layout == Some(Lang::En) && state.window.as_deref() == Some("org.kde.konsole")
        });
        actions.send(Action::Layout(&["us", "ru"], 1)).unwrap();
        until(&rx, |state| state.layout == Some(Lang::Ru));
        actions.send(Action::Window("firefox")).unwrap();
        until(&rx, |state| state.window.as_deref() == Some("firefox"));
        actions
            .send(Action::Layout(&["us", "ru", "de"], 1))
            .unwrap();
        until(&rx, |state| state.layout.is_none());

        let impostor = connect(&bus.address).unwrap();
        let refused: Result<(), _> = impostor
            .with_proxy(NAME, "/Agent", Duration::from_secs(5))
            .method_call(INTERFACE, "WindowActivated", ("keepassxc",));
        assert_eq!(
            refused.unwrap_err().name(),
            Some("org.freedesktop.DBus.Error.AccessDenied")
        );
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());

        kwin.expect_bind();
        for (hint, purpose, field) in [
            (0, 0, Field::Text),
            (PASSWORD.0, PASSWORD.1, Field::Password),
            (0, 0, Field::Text),
        ] {
            let started = Instant::now();
            kwin.activate(CONTEXT);
            kwin.content(CONTEXT, "s3cret", hint, purpose);
            until(&rx, |state| state.field == field);
            assert!(started.elapsed() < TICK);
            kwin.deactivate(CONTEXT);
            until(&rx, |state| state.field == Field::Unknown);
        }

        drop(kwin);
        agent.join().unwrap();
        assert!(stopped.load(Ordering::Relaxed));
        server.join().unwrap();
        plasma.join().unwrap();
        assert!(!script.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn only_the_us_ru_pair_is_supported() {
        assert_eq!(lang_at(&names(&["us", "ru"]), 0), Some(Lang::En));
        assert_eq!(lang_at(&names(&["us", "ru"]), 1), Some(Lang::Ru));
        assert_eq!(lang_at(&names(&["ru", "us"]), 0), Some(Lang::Ru));
        assert_eq!(lang_at(&names(&["ru", "us"]), 1), Some(Lang::En));
        for (list, index) in [
            (&["us", "ru", "de"][..], 0),
            (&["us", "ua"], 1),
            (&["us"], 0),
            (&["us", "ru"], 2),
        ] {
            assert_eq!(lang_at(&names(list), index), None);
        }
    }
}
