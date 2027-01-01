//! Цикл демона: события устройств -> движок -> коррекция под захватом клавиатур.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError, TryRecvError},
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{
    config::Config,
    devices::{Grab, Grabs},
    engine::{DeviceEvent, Engine},
    field::Field,
    injector::{Injector, KeyOutput, Pause},
    layout::Lang,
    session::SessionGuard,
};

const CONTROL_INTERVAL: Duration = Duration::from_millis(10);

/// Событие устройства с поколением сессии, в котором оно прочитано.
pub struct Message {
    pub generation: u64,
    pub event: DeviceEvent,
    /// Время события по ядру: отделяет ввод до захвата клавиатур от ввода под ним.
    pub at: SystemTime,
}

struct Capture<'a> {
    rx: &'a Receiver<Message>,
    guard: &'a SessionGuard,
    stopped: &'a AtomicBool,
    generation: u64,
    grabbed_at: SystemTime,
    queue: Vec<Message>,
    expected: Option<Lang>,
    switched: bool,
}

impl Capture<'_> {
    fn session_changed(&self) -> bool {
        self.guard.context().generation != self.generation
    }

    fn interrupted(&self) -> bool {
        self.stopped.load(Ordering::Relaxed) || self.session_changed()
    }

    fn replay<T: KeyOutput>(
        mut self,
        grab: Grab,
        injector: &mut Injector<T>,
        engine: &mut Engine,
        cfg: &Config,
    ) -> io::Result<()> {
        let mut queued = std::mem::take(&mut self.queue).into_iter();
        while !self.session_changed() {
            let message = match queued.next() {
                Some(message) => message,
                None if !injector.holding() || self.interrupted() => break,
                None => match self.rx.recv_timeout(CONTROL_INTERVAL) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
            };
            let captured = message.at >= self.grabbed_at;
            self.deliver(message, captured, injector, engine, cfg)?;
        }
        drop(grab);
        let released_at = SystemTime::now();
        loop {
            let message = match self.rx.recv_timeout(CONTROL_INTERVAL) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) if injector.holding() && !self.interrupted() => {
                    continue;
                }
                Err(_) => break,
            };
            let captured = (self.grabbed_at..released_at).contains(&message.at);
            self.deliver(message, captured, injector, engine, cfg)?;
            if !captured && !injector.holding() {
                break;
            }
        }
        injector.release_all()
    }

    fn deliver<T: KeyOutput>(
        &self,
        message: Message,
        captured: bool,
        injector: &mut Injector<T>,
        engine: &mut Engine,
        cfg: &Config,
    ) -> io::Result<()> {
        if let DeviceEvent::Key(key) = &message.event {
            if key.value == 0 || (captured && !self.session_changed()) {
                injector.forward(key.code, key.value)?;
            }
        }
        if message.generation == self.generation {
            engine.observe(message.event, cfg, Instant::now());
        } else {
            engine.discard(&message.event);
        }
        Ok(())
    }
}

fn describe((field, window): (Field, Option<&str>)) -> String {
    format!(
        "окно {}, поле: {}",
        window.unwrap_or("неизвестно"),
        match field {
            Field::Text => "обычное",
            Field::Password => "пароль, ввод не запоминается",
            Field::Unknown => "вид неизвестен",
        }
    )
}

/// Главный цикл: копит ввод в движке и выполняет готовые коррекции.
/// Возвращает `Ok` при остановке и ошибку записи в uinput.
pub fn run<T: KeyOutput>(
    rx: &Receiver<Message>,
    mut injector: Injector<T>,
    cfg: &Config,
    verbose: bool,
    guard: &SessionGuard,
    grabs: &Grabs,
    stopped: &AtomicBool,
) -> io::Result<()> {
    let mut engine = Engine::new(cfg, Instant::now());
    let mut generation = u64::MAX;
    let mut focus = None;
    loop {
        if stopped.load(Ordering::Relaxed) {
            return Ok(());
        }
        let context = guard.context();
        if generation != context.generation {
            generation = context.generation;
            eprintln!(
                "punto-rs: {}",
                if context.session.is_some() {
                    "локальная сессия доступна"
                } else {
                    "коррекция приостановлена: сессия недоступна или заблокирована"
                }
            );
            engine.observe(DeviceEvent::Session(context.session), cfg, Instant::now());
        }
        match rx.recv_timeout(CONTROL_INTERVAL) {
            Ok(message) => {
                let paused = engine.paused;
                if message.generation == generation && guard.context().generation == generation {
                    engine.observe(message.event, cfg, Instant::now());
                } else {
                    engine.discard(&message.event);
                }
                if engine.paused != paused {
                    eprintln!(
                        "punto-rs: {}",
                        if engine.paused {
                            "пауза включена"
                        } else {
                            "пауза выключена"
                        }
                    );
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        if verbose {
            let current = engine.focus().map(describe);
            if focus != current {
                eprintln!(
                    "punto-rs: {}",
                    current.as_deref().unwrap_or("данных агента нет")
                );
                focus = current;
            }
        }
        if let Some(fix) = engine.take_ready(cfg, Instant::now()) {
            if verbose {
                eprintln!(
                    "punto-rs: исправляю {} нажатий ({})",
                    fix.strokes.len(),
                    match (fix.auto, fix.phrase) {
                        (true, _) => "авто",
                        (false, true) => "фраза",
                        (false, false) => "слово",
                    }
                );
            }
            let grabbed_at = SystemTime::now();
            let grab = match grabs.grab() {
                Ok(grab) => grab,
                Err(err) => {
                    eprintln!("punto-rs: клавиатуры не захвачены, исправление пропущено: {err}");
                    engine.invalidate();
                    continue;
                }
            };
            let mut capture = Capture {
                rx,
                guard,
                stopped,
                generation,
                grabbed_at,
                queue: Vec::new(),
                expected: engine.layout().map(Lang::other),
                switched: false,
            };
            let result = injector.fix(&fix.strokes, cfg, |pause| {
                wait_for_input(&mut capture, &mut engine, cfg, pause)
            });
            match result {
                Ok(()) if capture.switched => engine.switched(),
                Ok(()) if capture.expected.is_some() => eprintln!(
                    "punto-rs: смена раскладки не подтверждена; проверьте layout-switch и switch-delay"
                ),
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    engine.invalidate();
                    eprintln!(
                        "punto-rs: коррекция прервана; буфер сброшен, текст мог быть изменён частично"
                    );
                }
                Err(err) => return Err(err),
            }
            capture.replay(grab, &mut injector, &mut engine, cfg)?;
        }
    }
}

fn wait_for_input(
    capture: &mut Capture,
    engine: &mut Engine,
    cfg: &Config,
    pause: Pause,
) -> io::Result<()> {
    let rx = capture.rx;
    let deadline = Instant::now() + pause.duration();
    loop {
        if capture.switched && matches!(pause, Pause::Switch(_)) {
            return Ok(());
        }
        if capture.interrupted() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "завершение или смена сессии",
            ));
        }
        let message = match rx.try_recv() {
            Ok(message) => Some(message),
            Err(TryRecvError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "поток событий закрыт",
                ));
            }
            Err(TryRecvError::Empty) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(());
                }
                match rx.recv_timeout(remaining.min(CONTROL_INTERVAL)) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "поток событий закрыт",
                        ));
                    }
                    Err(RecvTimeoutError::Timeout) => None,
                }
            }
        };
        if let Some(message) = message {
            let expected_event = match &message.event {
                DeviceEvent::Key(_) => true,
                DeviceEvent::Agent(Some(state)) => engine.same_focus(state),
                _ => false,
            };
            let captured = expected_event
                && message.generation == capture.generation
                && message.at >= capture.grabbed_at;
            if captured {
                if let DeviceEvent::Agent(Some(state)) = &message.event {
                    capture.switched |= state.layout.is_some() && state.layout == capture.expected;
                }
                capture.queue.push(message);
                continue;
            }
            if message.generation == capture.generation {
                engine.during_fix(message.event, cfg, Instant::now());
            } else {
                engine.discard(&message.event);
            }
            return Err(io::Error::new(io::ErrorKind::Interrupted, "новый ввод"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engine::{AgentState, KeyEvent},
        keys,
        session::ActiveSession,
    };
    use std::{
        sync::{
            mpsc::{self, SyncSender},
            Arc, Mutex,
        },
        thread,
    };

    fn key(code: u16, value: i32) -> DeviceEvent {
        DeviceEvent::Key(KeyEvent {
            device_id: 1,
            code,
            value,
        })
    }

    fn message(generation: u64, event: DeviceEvent) -> Message {
        Message {
            generation,
            event,
            at: SystemTime::now(),
        }
    }

    struct TestOutput {
        events: Arc<Mutex<Vec<(u16, i32)>>>,
        tx: SyncSender<Message>,
        during_fix: Vec<DeviceEvent>,
        fail_after: Option<usize>,
        stop_after: usize,
        stopped: Arc<AtomicBool>,
    }
    impl KeyOutput for TestOutput {
        fn emit_key(&mut self, code: u16, value: i32) -> io::Result<()> {
            let mut events = self.events.lock().unwrap();
            events.push((code, value));
            let count = events.len();
            if count == 1 {
                for event in self.during_fix.drain(..) {
                    self.tx.send(message(0, event)).unwrap();
                }
            }
            if self.fail_after == Some(count) {
                return Err(io::Error::other("simulated write failure"));
            }
            if count == self.stop_after {
                self.stopped.store(true, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    const CORRECTION: [(u16, i32); 8] = [
        (14, 1),
        (14, 0),
        (125, 1),
        (57, 1),
        (57, 0),
        (125, 0),
        (30, 1),
        (30, 0),
    ];

    #[test]
    fn event_loop_cancels_replay_and_does_not_reuse_aborted_buffer() {
        let during_fix = vec![
            DeviceEvent::Click,
            key(keys::KEY_INSERT, 1),
            key(keys::KEY_INSERT, 0),
        ];
        let (events, result) = run_test(during_fix, None);
        assert!(result.is_ok());
        assert_eq!(events, vec![(14, 1), (14, 0), (110, 1), (110, 0)]);
    }

    #[test]
    fn event_loop_exits_on_write_failure_after_releasing_key() {
        let (events, result) = run_test(Vec::new(), Some(1));
        assert!(result.is_err());
        assert_eq!(events, vec![(14, 1), (14, 0)]);
    }

    #[test]
    fn event_loop_completes_exact_correction() {
        let (events, result) = run_test(Vec::new(), None);
        assert!(result.is_ok());
        assert_eq!(events, CORRECTION);
    }

    #[test]
    fn test_event_loop_typing_during_fix_replayed_after_it() {
        let (events, result) = run_test(vec![key(48, 1), key(48, 0)], None);
        assert!(result.is_ok());
        assert_eq!(events, [&CORRECTION[..], &[(48, 1), (48, 0)]].concat());
    }

    fn run_test(
        during_fix: Vec<DeviceEvent>,
        fail_after: Option<usize>,
    ) -> (Vec<(u16, i32)>, io::Result<()>) {
        let (tx, rx) = mpsc::sync_channel(32);
        for code in [30, keys::KEY_INSERT] {
            for value in [1, 0] {
                tx.send(message(0, key(code, value))).unwrap();
            }
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let (finished_tx, finished_rx) = mpsc::channel();
        let watchdog = thread::spawn(move || {
            if finished_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                stop.store(true, Ordering::Relaxed);
            }
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let injector = Injector::with_output(TestOutput {
            events: events.clone(),
            tx,
            during_fix,
            fail_after,
            stop_after: 8,
            stopped: stopped.clone(),
        });
        let cfg = Config {
            session_guard: false,
            key_delay_ms: 1,
            post_backspace_ms: 0,
            switch_delay_ms: 0,
            ..Config::default()
        };
        let result = run(
            &rx,
            injector,
            &cfg,
            false,
            &SessionGuard::new(false),
            &Grabs::default(),
            &stopped,
        );
        let _ = finished_tx.send(());
        watchdog.join().unwrap();
        let events = events.lock().unwrap().clone();
        (events, result)
    }

    fn wait(
        rx: &Receiver<Message>,
        guard: &SessionGuard,
        generation: u64,
        stopped: bool,
        pause: Pause,
    ) -> (io::Result<()>, usize) {
        let cfg = Config {
            session_guard: false,
            ..Config::default()
        };
        let mut engine = Engine::new(&cfg, Instant::now());
        let stopped = AtomicBool::new(stopped);
        let mut capture = Capture {
            rx,
            guard,
            stopped: &stopped,
            generation,
            grabbed_at: SystemTime::now(),
            queue: Vec::new(),
            expected: None,
            switched: false,
        };
        let result = wait_for_input(&mut capture, &mut engine, &cfg, pause);
        (result, capture.queue.len())
    }

    #[test]
    fn new_input_interrupts_long_wait_immediately() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(message(0, DeviceEvent::Click)).unwrap();
        let started = Instant::now();
        let (result, _) = wait(
            &rx,
            &SessionGuard::new(false),
            0,
            false,
            Pause::Fixed(Duration::from_secs(2)),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn session_change_and_shutdown_cancel_before_next_key() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let guard = SessionGuard::new(true);
        guard.set(Some(session()));
        assert!(wait(&rx, &guard, 0, false, Pause::Fixed(Duration::ZERO))
            .0
            .is_err());
        assert!(wait(&rx, &guard, 1, true, Pause::Fixed(Duration::ZERO))
            .0
            .is_err());
    }

    #[test]
    fn wait_for_input_closed_stream_or_stale_generation_interrupts() {
        let guard = SessionGuard::new(false);
        let (tx, rx) = mpsc::sync_channel(1);
        drop(tx);
        let (result, _) = wait(&rx, &guard, 0, false, Pause::Fixed(Duration::from_secs(2)));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(message(5, DeviceEvent::Click)).unwrap();
        let (result, _) = wait(&rx, &guard, 0, false, Pause::Fixed(Duration::from_secs(2)));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn test_wait_for_input_key_before_grab_interrupts_after_grab_queued() {
        let guard = SessionGuard::new(false);
        let (tx, rx) = mpsc::sync_channel(2);
        tx.send(Message {
            generation: 0,
            event: key(30, 1),
            at: SystemTime::UNIX_EPOCH,
        })
        .unwrap();
        let (result, queued) = wait(&rx, &guard, 0, false, Pause::Fixed(Duration::ZERO));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(queued, 0);
        let (tx, rx) = mpsc::sync_channel(2);
        let (result, queued) = {
            let later = SystemTime::now() + Duration::from_secs(60);
            for event in [key(30, 1), key(30, 0)] {
                tx.send(Message {
                    generation: 0,
                    event,
                    at: later,
                })
                .unwrap();
            }
            wait(&rx, &guard, 0, false, Pause::Fixed(Duration::ZERO))
        };
        assert!(result.is_ok());
        assert_eq!(queued, 2);
    }

    fn session() -> ActiveSession {
        ActiveSession {
            id: "s1".into(),
            uid: Some(1000),
        }
    }

    fn agent(layout: Option<Lang>, focus: u64) -> DeviceEvent {
        DeviceEvent::Agent(Some(AgentState {
            uid: 1000,
            layout,
            window: Some("org.kde.kate".into()),
            focus,
            field: Field::Text,
        }))
    }

    fn wait_for_agent(event: DeviceEvent, limit: Duration) -> (io::Result<()>, bool, Duration) {
        let cfg = Config {
            session_guard: false,
            ..Config::default()
        };
        let guard = SessionGuard::new(false);
        let stopped = AtomicBool::new(false);
        let mut engine = Engine::new(&cfg, Instant::now());
        engine.observe(DeviceEvent::Session(Some(session())), &cfg, Instant::now());
        engine.observe(agent(Some(Lang::En), 1), &cfg, Instant::now());
        let (tx, rx) = mpsc::sync_channel(1);
        let mut capture = Capture {
            rx: &rx,
            guard: &guard,
            stopped: &stopped,
            generation: 0,
            grabbed_at: SystemTime::now(),
            queue: Vec::new(),
            expected: Some(Lang::Ru),
            switched: false,
        };
        tx.send(Message {
            generation: 0,
            event,
            at: SystemTime::now() + Duration::from_secs(60),
        })
        .unwrap();
        let started = Instant::now();
        let result = wait_for_input(&mut capture, &mut engine, &cfg, Pause::Switch(limit));
        (result, capture.switched, started.elapsed())
    }

    #[test]
    fn test_switch_pause_ends_only_on_expected_layout() {
        let (result, switched, elapsed) =
            wait_for_agent(agent(Some(Lang::Ru), 1), Duration::from_secs(2));
        assert!(result.is_ok() && switched);
        assert!(elapsed < Duration::from_secs(1));
        for layout in [Some(Lang::En), None] {
            let limit = Duration::from_millis(50);
            let (result, switched, elapsed) = wait_for_agent(agent(layout, 1), limit);
            assert!(result.is_ok() && !switched);
            assert!(elapsed >= limit);
        }
    }

    #[test]
    fn test_window_change_or_lost_agent_interrupts_fix() {
        for event in [agent(Some(Lang::Ru), 2), DeviceEvent::Agent(None)] {
            let (result, switched, _) = wait_for_agent(event, Duration::from_secs(2));
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert!(!switched);
        }
    }

    #[test]
    fn test_replay_drops_captured_keys_after_session_change() {
        let (tx, rx) = mpsc::sync_channel(4);
        let events = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let mut injector = Injector::with_output(TestOutput {
            events: events.clone(),
            tx,
            during_fix: Vec::new(),
            fail_after: None,
            stop_after: 8,
            stopped: stopped.clone(),
        });
        let cfg = Config::default();
        let mut engine = Engine::new(&cfg, Instant::now());
        let guard = SessionGuard::new(true);
        guard.set(Some(session()));
        let generation = guard.context().generation;
        let grabs = Grabs::default();
        let capture = Capture {
            rx: &rx,
            guard: &guard,
            stopped: &stopped,
            generation,
            grabbed_at: SystemTime::now(),
            queue: vec![
                message(generation, key(30, 1)),
                message(generation, key(30, 0)),
            ],
            expected: None,
            switched: false,
        };
        guard.set(None);
        capture
            .replay(grabs.grab().unwrap(), &mut injector, &mut engine, &cfg)
            .unwrap();
        assert!(events.lock().unwrap().is_empty());
    }

    #[test]
    fn test_replay_key_pressed_under_grab_released_after_it_not_left_held() {
        let (tx, rx) = mpsc::sync_channel(4);
        let grabbed_at = SystemTime::now() - Duration::from_secs(1);
        for (value, at) in [
            (1, grabbed_at + Duration::from_millis(500)),
            (0, SystemTime::now() + Duration::from_secs(60)),
        ] {
            tx.send(Message {
                generation: 0,
                event: key(keys::KEY_SPACE, value),
                at,
            })
            .unwrap();
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let mut injector = Injector::with_output(TestOutput {
            events: events.clone(),
            tx,
            during_fix: Vec::new(),
            fail_after: None,
            stop_after: 8,
            stopped: stopped.clone(),
        });
        let cfg = Config {
            session_guard: false,
            ..Config::default()
        };
        let mut engine = Engine::new(&cfg, Instant::now());
        let guard = SessionGuard::new(false);
        let grabs = Grabs::default();
        let capture = Capture {
            rx: &rx,
            guard: &guard,
            stopped: &stopped,
            generation: 0,
            grabbed_at,
            queue: Vec::new(),
            expected: None,
            switched: false,
        };
        capture
            .replay(grabs.grab().unwrap(), &mut injector, &mut engine, &cfg)
            .unwrap();
        assert!(!injector.holding());
        assert_eq!(
            *events.lock().unwrap(),
            [(keys::KEY_SPACE, 1), (keys::KEY_SPACE, 0)]
        );
    }

    #[test]
    fn test_auto_fix_on_space_and_undo_by_hotkey() {
        const WORD: [u16; 7] = [34, 35, 48, 32, 20, 49, keys::KEY_SPACE];
        let guard = SessionGuard::new(true);
        guard.set(Some(session()));
        let generation = guard.context().generation;
        let (tx, rx) = mpsc::sync_channel(64);
        let send = |event| tx.send(message(generation, event)).unwrap();
        send(agent(Some(Lang::En), 1));
        for code in WORD {
            send(key(code, 1));
            send(key(code, 0));
        }
        let mut fix = [(14, 1), (14, 0)].repeat(WORD.len());
        fix.extend([(125, 1), (57, 1), (57, 0), (125, 0)]);
        fix.extend(WORD.iter().flat_map(|code| [(*code, 1), (*code, 0)]));
        let events = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let typed = tx.clone();
        let output = events.clone();
        let (half, all) = (fix.len(), fix.len() * 2);
        let insert = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(1);
            while output.lock().unwrap().len() < half && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(50));
            for event in [key(keys::KEY_INSERT, 1), key(keys::KEY_INSERT, 0)] {
                typed.send(message(generation, event)).unwrap();
            }
        });
        let injector = Injector::with_output(Plasma {
            events: events.clone(),
            tx,
            generation,
            layout: Lang::En,
            stop_after: all,
            stopped: stopped.clone(),
        });
        let cfg = Config {
            auto_switch: true,
            switch_delay_ms: 900,
            ..Config::default()
        };
        let started = Instant::now();
        let watchdog = stopped.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(1800));
            watchdog.store(true, Ordering::Relaxed);
        });
        run(
            &rx,
            injector,
            &cfg,
            false,
            &guard,
            &Grabs::default(),
            &stopped,
        )
        .unwrap();
        insert.join().unwrap();
        assert_eq!(*events.lock().unwrap(), fix.repeat(2));
        assert!(started.elapsed() < Duration::from_millis(1700));
    }

    struct Plasma {
        events: Arc<Mutex<Vec<(u16, i32)>>>,
        tx: SyncSender<Message>,
        generation: u64,
        layout: Lang,
        stop_after: usize,
        stopped: Arc<AtomicBool>,
    }

    impl KeyOutput for Plasma {
        fn emit_key(&mut self, code: u16, value: i32) -> io::Result<()> {
            let mut events = self.events.lock().unwrap();
            events.push((code, value));
            if events.ends_with(&[(125, 1), (57, 1)]) {
                self.layout = self.layout.other();
                self.tx
                    .send(message(self.generation, agent(Some(self.layout), 1)))
                    .unwrap();
            }
            if events.len() == self.stop_after {
                self.stopped.store(true, Ordering::Relaxed);
            }
            Ok(())
        }
    }
}
