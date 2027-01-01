//! Пассивное чтение evdev и прерываемая коррекция через uinput.

mod agent;
mod config;
mod daemon;
mod devices;
mod engine;
mod field;
mod injector;
mod instance;
mod keys;
mod layout;
mod link;
mod session;
mod state;

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::AtomicBool,
        mpsc::{self, SyncSender},
        Arc,
    },
    thread,
};

use signal_hook::consts::{SIGINT, SIGTERM};

use config::Config;
use daemon::Message;
use injector::Injector;
use instance::InstanceLock;
use session::SessionGuard;

const VIRTUAL_NAME: &str = "punto-rs virtual keyboard";
const DEFAULT_CONFIG: &str = "/etc/punto-rs/config.conf";

fn main() {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG);
    let mut explicit_config = false;
    let mut verbose = false;
    let mut check_config = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => {
                config_path = args
                    .next()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| die("--config требует путь к файлу"));
                explicit_config = true;
            }
            "-v" | "--verbose" => verbose = true,
            "--check-config" => check_config = true,
            "--check-session" => {
                match session::check() {
                    Ok(Some(session)) => {
                        println!("punto-rs: локальная графическая сессия {} доступна", session.id)
                    }
                    Ok(None) => die("локальная графическая сессия недоступна, заблокирована или не поддерживается"),
                    Err(err) => die(&format!("проверка logind: {err}")),
                }
                return;
            }
            "--agent" => {
                run_agent();
                return;
            }
            "-l" | "--list-devices" => {
                devices::list_devices();
                return;
            }
            "-V" | "--version" => {
                println!("punto-rs {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "-h" | "--help" => {
                print_help();
                return;
            }
            other => die(&format!("неизвестный аргумент: {other}")),
        }
    }
    let cfg = if !explicit_config && !check_config && matches!(config_path.try_exists(), Ok(false))
    {
        eprintln!("punto-rs: {DEFAULT_CONFIG} отсутствует, используются значения по умолчанию");
        Config::default()
    } else {
        Config::load(&config_path).unwrap_or_else(|err| die(&err))
    };
    if check_config {
        println!("punto-rs: конфиг корректен");
        return;
    }
    let _instance = InstanceLock::acquire(Path::new("/run/punto-rs"))
        .unwrap_or_else(|err| die(&format!("блокировка экземпляра: {err}")));
    // Старые версии ещё не брали файловую блокировку.
    if evdev::enumerate().any(|(_, device)| device.name() == Some(VIRTUAL_NAME)) {
        die("виртуальная клавиатура punto-rs уже существует; сначала остановите предыдущий экземпляр");
    }
    let stopped = stop_flag();
    let injector = Injector::new(VIRTUAL_NAME).unwrap_or_else(|err| {
        eprintln!("punto-rs: не удалось создать виртуальную клавиатуру (/dev/uinput): {err}");
        std::process::exit(1)
    });
    let guard = SessionGuard::new(cfg.session_guard);
    if cfg.session_guard {
        let guard = guard.clone();
        let stopped = stopped.clone();
        thread::spawn(move || guard.monitor(&stopped));
    } else {
        eprintln!("punto-rs: session-guard=no — блокировка экрана и смена сессии не отслеживаются");
    }
    let (tx, rx) = mpsc::sync_channel::<Message>(1024);
    let grabs = devices::Grabs::default();
    if cfg.auto_switch {
        listen_to_agent(tx.clone(), guard.clone(), stopped.clone());
    }
    devices::watch(tx, &cfg, guard.clone(), grabs.clone(), stopped.clone());
    eprintln!(
        "punto-rs {} запущен: слово {:?}, фраза {:?}, пауза {:?}",
        env!("CARGO_PKG_VERSION"),
        cfg.hotkey,
        cfg.phrase_hotkey,
        cfg.pause_hotkey
    );
    if let Err(err) = daemon::run(&rx, injector, &cfg, verbose, &guard, &grabs, &stopped) {
        eprintln!("punto-rs: инжект остановлен после ошибки: {err}");
        std::process::exit(1);
    }
}

fn stop_flag() -> Arc<AtomicBool> {
    let stopped = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, stopped.clone())
            .unwrap_or_else(|err| die(&format!("обработчик завершения: {err}")));
    }
    stopped
}

fn listen_to_agent(tx: SyncSender<Message>, guard: SessionGuard, stopped: Arc<AtomicBool>) {
    let listener = match link::listen(Path::new(link::SOCKET)) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!(
                "punto-rs: автоисправление недоступно, сокет {} не создан: {err}",
                link::SOCKET
            );
            return;
        }
    };
    thread::spawn(move || {
        if let Err(err) = link::serve(&listener, &tx, &guard, &stopped) {
            eprintln!("punto-rs: приём данных агента остановлен: {err}");
        }
    });
}

fn run_agent() {
    let directory = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| die("XDG_RUNTIME_DIR не задан: агент работает в сессии пользователя"));
    let watch = field::Watch::inherited().unwrap_or_else(|err| {
        eprintln!("punto-rs: соединение с KWin не принято: {err}");
        None
    });
    if watch.is_none() {
        eprintln!(
            "punto-rs: агент запущен не KWin, поля паролей не распознаются; выберите Punto RS в настройках виртуальной клавиатуры"
        );
    }
    agent::run(
        Path::new(link::SOCKET),
        &directory.join("punto-rs-window.js"),
        || dbus::channel::Channel::get_private(dbus::channel::BusType::Session),
        watch,
        &stop_flag(),
    );
}

fn print_help() {
    println!("punto-rs — исправление раскладки набранного текста\n\nИспользование: punto-rs [опции]\n\n  -c, --config <файл>  конфиг (по умолчанию {DEFAULT_CONFIG})\n      --agent          агент сессии KDE, его запускает KWin\n      --check-config   проверить конфиг без открытия устройств\n      --check-session  проверить доступность сессии через logind\n  -l, --list-devices   показать устройства ввода\n  -v, --verbose        подробный вывод\n  -V, --version        версия\n  -h, --help           справка\n\nПауза/возобновление: Super+Pause (pause-hotkey).\nДля запуска нужны права на /dev/input/*, /dev/uinput и /run/punto-rs.");
}
fn die(message: &str) -> ! {
    eprintln!("punto-rs: {message}");
    std::process::exit(2);
}
