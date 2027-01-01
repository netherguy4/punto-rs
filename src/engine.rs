//! Состояние набора и горячих клавиш без доступа к устройствам и часам ОС.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use crate::{
    config::Config,
    field::Field,
    keys,
    layout::{self, Lang},
    session::ActiveSession,
    state::{Buffer, Stroke},
};

#[derive(Debug)]
pub struct KeyEvent {
    pub device_id: u64,
    pub code: u16,
    pub value: i32,
}

#[derive(Debug)]
pub enum DeviceEvent {
    Resynced { device_id: u64, held_keys: Vec<u16> },
    Key(KeyEvent),
    Click,
    Disconnected(u64),
    Session(Option<ActiveSession>),
    LostEvents(u64),
    Agent(Option<AgentState>),
}

/// Последнее состояние рабочего стола, которое сообщил агент пользователя `uid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentState {
    pub uid: u32,
    /// Активная раскладка; `None` - неизвестна или не пара `us`/`ru`.
    pub layout: Option<Lang>,
    /// Класс активного окна в нижнем регистре; `None` - неизвестен.
    pub window: Option<String>,
    /// Номер активации окна: растёт и при переходе между окнами одного класса.
    pub focus: u64,
    /// Вид поля ввода в фокусе.
    pub field: Field,
}

#[derive(Default)]
struct HeldKeys {
    keys: HashSet<(u64, u16)>,
}

impl HeldKeys {
    fn observe(&mut self, event: &DeviceEvent) {
        match event {
            DeviceEvent::Resynced {
                device_id,
                held_keys,
            } => {
                self.keys.retain(|(id, _)| id != device_id);
                self.keys
                    .extend(held_keys.iter().map(|code| (*device_id, *code)));
            }
            DeviceEvent::Key(event) => match event.value {
                0 => {
                    self.keys.remove(&(event.device_id, event.code));
                }
                1 => {
                    self.keys.insert((event.device_id, event.code));
                }
                _ => {}
            },
            DeviceEvent::Disconnected(device_id) => self.keys.retain(|(id, _)| id != device_id),
            _ => {}
        }
    }
    fn matches(&self, hotkey: &[u16]) -> bool {
        hotkey
            .iter()
            .all(|required| self.keys.iter().any(|(_, code)| code == required))
            && self.keys.iter().all(|(_, code)| hotkey.contains(code))
    }
    fn shift(&self) -> bool {
        self.keys.iter().any(|(_, code)| keys::is_shift(*code))
    }
    fn command(&self) -> bool {
        self.keys
            .iter()
            .any(|(_, code)| keys::is_command_modifier(*code))
    }
}

fn listed(apps: &[String], window: &str) -> bool {
    let short = window.rsplit('.').next().unwrap_or(window);
    apps.iter().any(|app| app == window || app == short)
}

fn short_words_before(phrase: &[Stroke], mut start: usize, shown: Lang) -> usize {
    while start >= 2 && phrase[start - 1].code == keys::KEY_SPACE {
        let end = start - 1;
        let begin = phrase[..end]
            .iter()
            .rposition(|stroke| keys::is_separator(stroke.code))
            .map_or(0, |index| index + 1);
        let letters: Vec<(u16, bool)> = phrase[begin..end]
            .iter()
            .map(|stroke| (stroke.code, stroke.shift))
            .collect();
        if letters.is_empty() || !layout::short_wrong(&letters, shown) {
            break;
        }
        start = begin;
    }
    start
}

pub struct PendingFix {
    pub strokes: Vec<Stroke>,
    pub phrase: bool,
    /// Найдено детектором на пробеле, а не по хоткею.
    pub auto: bool,
    trigger: u16,
    ready_at: Option<Instant>,
}

pub struct Engine {
    buffer: Buffer,
    held: HeldKeys,
    pending: Option<PendingFix>,
    pub paused: bool,
    session: Option<ActiveSession>,
    last_input: Instant,
    unsynced: HashSet<u64>,
    agent: Option<AgentState>,
}

impl Engine {
    pub fn new(cfg: &Config, now: Instant) -> Self {
        Self {
            buffer: Buffer::new(cfg.max_strokes),
            held: HeldKeys::default(),
            pending: None,
            paused: false,
            session: (!cfg.session_guard).then(ActiveSession::unguarded),
            last_input: now,
            unsynced: HashSet::new(),
            agent: None,
        }
    }

    fn active_agent(&self) -> Option<&AgentState> {
        let uid = self.session.as_ref()?.uid?;
        self.agent.as_ref().filter(|agent| agent.uid == uid)
    }

    /// Раскладка по данным агента пользователя активной сессии.
    pub fn layout(&self) -> Option<Lang> {
        self.active_agent()?.layout
    }

    /// Отличается ли `state` от известного только раскладкой: тогда это может
    /// быть ответ на свою же смену раскладки, а не переход в другое окно или поле.
    pub fn same_focus(&self, state: &AgentState) -> bool {
        self.active_agent().is_some_and(|agent| {
            AgentState {
                layout: agent.layout,
                ..state.clone()
            } == *agent
        })
    }

    /// Агент подтвердил раскладку, на которую переключила коррекция. Его
    /// сообщение о той же смене после этого не сбрасывает буфер.
    pub fn switched(&mut self) {
        if let Some(agent) = &mut self.agent {
            agent.layout = agent.layout.map(Lang::other);
        }
    }

    fn excluded(&self, cfg: &Config) -> bool {
        if cfg.exclude_apps.is_empty() {
            return false;
        }
        let Some(window) = self
            .active_agent()
            .and_then(|agent| agent.window.as_deref())
        else {
            return true;
        };
        listed(&cfg.exclude_apps, window)
    }

    /// Вид поля в фокусе и класс окна по данным агента.
    pub fn focus(&self) -> Option<(Field, Option<&str>)> {
        self.active_agent()
            .map(|agent| (agent.field, agent.window.as_deref()))
    }

    fn in_password(&self) -> bool {
        matches!(self.focus(), Some((Field::Password, _)))
    }

    fn auto_allowed(&self, cfg: &Config) -> bool {
        cfg.auto_switch
            && !self.excluded(cfg)
            && match self.focus() {
                Some((Field::Text, _)) => true,
                Some((Field::Unknown, Some(window))) => listed(&cfg.unknown_field_apps, window),
                _ => false,
            }
    }

    fn check_last_word(&mut self, cfg: &Config) {
        if !self.auto_allowed(cfg) {
            return;
        }
        let Some(shown) = self.layout() else {
            return;
        };
        let word = self.buffer.last_word();
        let letters: Vec<(u16, bool)> = word
            .iter()
            .take_while(|stroke| !keys::is_separator(stroke.code))
            .map(|stroke| (stroke.code, stroke.shift))
            .collect();
        if word.len() == letters.len() + 1 && layout::wrong_layout(&letters, shown) {
            let phrase = self.buffer.phrase();
            let start = short_words_before(phrase, phrase.len() - word.len(), shown);
            self.pending = Some(PendingFix {
                strokes: phrase[start..].to_vec(),
                phrase: false,
                auto: true,
                trigger: keys::KEY_SPACE,
                ready_at: None,
            });
        }
    }

    fn observe_device_state(&mut self, event: &DeviceEvent) {
        self.held.observe(event);
        match event {
            DeviceEvent::LostEvents(id) => {
                self.unsynced.insert(*id);
            }
            DeviceEvent::Resynced { device_id, .. } | DeviceEvent::Disconnected(device_id) => {
                self.unsynced.remove(device_id);
            }
            _ => {}
        }
    }

    pub fn invalidate(&mut self) {
        self.buffer.clear();
        self.pending = None;
    }

    pub fn expire(&mut self, cfg: &Config, now: Instant) {
        if now.duration_since(self.last_input) >= Duration::from_millis(cfg.buffer_timeout_ms) {
            self.invalidate();
        }
    }

    fn observe_pending(&mut self, event: &KeyEvent, now: Instant) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        let typed =
            !self.held.command() && (keys::is_char(event.code) || keys::is_separator(event.code));
        if pending.auto && event.value == 1 && (typed || keys::is_shift(event.code)) {
            if typed {
                let shift = self.held.shift();
                self.buffer.push(event.code, shift);
                pending.strokes.push(Stroke {
                    code: event.code,
                    shift,
                });
            }
            pending.ready_at = None;
            self.last_input = now;
        } else if event.value == 1
            || (event.value == 2 && (pending.auto || event.code != pending.trigger))
        {
            self.invalidate();
        } else if self.held.keys.is_empty() {
            pending.ready_at = Some(now + Duration::from_millis(30));
        }
    }

    pub fn observe(&mut self, event: DeviceEvent, cfg: &Config, now: Instant) {
        self.expire(cfg, now);
        self.observe_device_state(&event);
        if let DeviceEvent::Session(session) = event {
            self.session = session;
            self.invalidate();
            return;
        }
        if let DeviceEvent::Agent(agent) = event {
            if self.agent != agent {
                self.agent = agent;
                self.invalidate();
            }
            return;
        }
        let DeviceEvent::Key(event) = event else {
            self.invalidate();
            return;
        };
        if event.value == 1
            && cfg.pause_hotkey.last() == Some(&event.code)
            && self.held.matches(&cfg.pause_hotkey)
        {
            self.paused = !self.paused;
            self.invalidate();
            return;
        }
        if self.paused || self.session.is_none() || !self.unsynced.is_empty() || self.in_password()
        {
            self.invalidate();
            return;
        }
        if self.pending.is_some() {
            self.observe_pending(&event, now);
            return;
        }
        if event.value == 0 {
            return;
        }
        self.last_input = now;
        // Повтор на уровне evdev не гарантирует столько же символов в Wayland.
        if event.value != 1 {
            self.invalidate();
            return;
        }
        let phrase = if cfg.phrase_hotkey.last() == Some(&event.code)
            && self.held.matches(&cfg.phrase_hotkey)
        {
            Some(true)
        } else if cfg.hotkey.last() == Some(&event.code) && self.held.matches(&cfg.hotkey) {
            Some(false)
        } else {
            None
        };
        if let Some(phrase) = phrase {
            let strokes = if phrase {
                self.buffer.phrase()
            } else {
                self.buffer.last_word()
            };
            if !strokes.is_empty() {
                self.pending = Some(PendingFix {
                    strokes: strokes.to_vec(),
                    phrase,
                    auto: false,
                    trigger: event.code,
                    ready_at: None,
                });
            }
            return;
        }
        if self.held.matches(&cfg.layout_switch) {
            self.invalidate();
            return;
        }
        if keys::is_shift(event.code) || keys::is_command_modifier(event.code) {
            return;
        }
        if self.held.command() {
            self.invalidate();
        } else if event.code == keys::KEY_BACKSPACE {
            self.buffer.backspace();
        } else if event.code == keys::KEY_TAB || keys::is_phrase_end(event.code) {
            self.invalidate();
        } else if keys::is_char(event.code) || keys::is_separator(event.code) {
            self.buffer.push(event.code, self.held.shift());
            if event.code == keys::KEY_SPACE {
                self.check_last_word(cfg);
            }
        } else {
            self.invalidate();
        }
    }

    pub fn take_ready(&mut self, cfg: &Config, now: Instant) -> Option<PendingFix> {
        self.expire(cfg, now);
        if self
            .pending
            .as_ref()
            .is_some_and(|fix| fix.ready_at.is_some_and(|at| at <= now))
            && self.held.keys.is_empty()
        {
            self.pending.take()
        } else {
            None
        }
    }

    pub fn discard(&mut self, event: &DeviceEvent) {
        self.observe_device_state(event);
        if let DeviceEvent::Agent(agent) = event {
            self.agent.clone_from(agent);
        }
        self.invalidate();
    }

    pub fn during_fix(&mut self, event: DeviceEvent, cfg: &Config, now: Instant) {
        self.invalidate();
        self.observe(event, cfg, now);
        self.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Harness {
        engine: Engine,
        cfg: Config,
        now: Instant,
    }
    impl Harness {
        fn new() -> Self {
            let cfg = Config {
                session_guard: false,
                ..Config::default()
            };
            let now = Instant::now();
            Self {
                engine: Engine::new(&cfg, now),
                cfg,
                now,
            }
        }
        fn event(&mut self, event: DeviceEvent) {
            self.engine.observe(event, &self.cfg, self.now);
        }
        fn key(&mut self, device_id: u64, code: u16, value: i32) {
            self.event(DeviceEvent::Key(KeyEvent {
                device_id,
                code,
                value,
            }));
        }
        fn tap(&mut self, code: u16) {
            self.key(1, code, 1);
            self.key(1, code, 0);
        }
        fn ready(&mut self) -> Option<PendingFix> {
            self.now += Duration::from_millis(31);
            self.engine.take_ready(&self.cfg, self.now)
        }
        fn fix(&mut self) -> Option<PendingFix> {
            self.tap(keys::KEY_INSERT);
            self.ready()
        }
    }

    #[test]
    fn word_and_phrase_preserve_shift_and_trailing_space() {
        let mut h = Harness::new();
        h.tap(16);
        h.tap(keys::KEY_SPACE);
        h.key(1, 42, 1);
        h.tap(17);
        h.key(1, 42, 0);
        h.tap(57);
        let fix = h.fix().unwrap();
        assert!(!fix.phrase);
        assert_eq!(
            fix.strokes,
            vec![
                Stroke {
                    code: 17,
                    shift: true
                },
                Stroke {
                    code: 57,
                    shift: false
                }
            ]
        );
        h.key(1, 125, 1);
        h.tap(110);
        h.key(1, 125, 0);
        let fix = h.ready().unwrap();
        assert!(fix.phrase);
        assert_eq!(fix.strokes.len(), 4);
    }

    #[test]
    fn navigation_tab_shift_tab_and_click_forget_previous_field() {
        for code in [
            keys::KEY_TAB,
            keys::KEY_ENTER,
            keys::KEY_KPENTER,
            105,
            106,
            102,
            107,
            111,
        ] {
            for shift in [false, true] {
                let mut h = Harness::new();
                h.tap(30);
                if shift {
                    h.key(1, 42, 1);
                }
                h.tap(code);
                if shift {
                    h.key(1, 42, 0);
                }
                assert!(h.fix().is_none(), "code={code}, shift={shift}");
            }
        }
        let mut h = Harness::new();
        h.tap(30);
        h.event(DeviceEvent::Click);
        assert!(h.fix().is_none());
    }

    #[test]
    fn shift_insert_does_not_correct() {
        let mut h = Harness::new();
        h.tap(30);
        h.key(1, 42, 1);
        h.tap(110);
        h.key(1, 42, 0);
        assert!(h.ready().is_none());
        assert!(h.fix().is_none());
    }

    #[test]
    fn waits_for_release_and_cancels_on_new_input() {
        let mut h = Harness::new();
        h.tap(30);
        h.key(1, 110, 1);
        assert!(h.ready().is_none());
        h.key(1, 110, 0);
        assert!(h.engine.take_ready(&h.cfg, h.now).is_none());
        h.tap(48);
        assert!(h.ready().is_none());
        assert!(h.fix().is_none());
    }

    #[test]
    fn same_modifier_on_two_keyboards_is_not_released_early() {
        let mut h = Harness::new();
        h.tap(30);
        h.key(1, 125, 1);
        h.key(2, 125, 1);
        h.tap(110);
        h.key(1, 125, 0);
        assert!(h.ready().is_none());
        h.key(2, 125, 0);
        assert!(h.ready().unwrap().phrase);
    }

    #[test]
    fn loss_and_device_reconnect_cancel_pending_and_replace_held_state() {
        let mut h = Harness::new();
        h.tap(30);
        h.tap(110);
        h.event(DeviceEvent::LostEvents(1));
        assert!(h.ready().is_none());
        h.key(1, 29, 1);
        h.event(DeviceEvent::Resynced {
            device_id: 1,
            held_keys: vec![],
        });
        h.tap(30);
        assert!(h.fix().is_some());
        h.event(DeviceEvent::Disconnected(1));
        assert!(h.fix().is_none());
    }

    #[test]
    fn no_correction_until_lost_device_is_resynchronized() {
        let mut h = Harness::new();
        h.event(DeviceEvent::LostEvents(2));
        h.tap(30);
        assert!(h.fix().is_none());
        h.event(DeviceEvent::Resynced {
            device_id: 2,
            held_keys: vec![],
        });
        h.tap(30);
        assert!(h.fix().is_some());
    }

    #[test]
    fn pause_and_session_changes_discard_sensitive_history() {
        let mut h = Harness::new();
        h.tap(30);
        h.key(1, 125, 1);
        h.tap(119);
        h.key(1, 125, 0);
        assert!(h.engine.paused);
        h.tap(48);
        assert!(h.fix().is_none());
        h.key(1, 125, 1);
        h.tap(119);
        h.key(1, 125, 0);
        assert!(!h.engine.paused);
        assert!(h.fix().is_none());
        h.tap(30);
        h.event(DeviceEvent::Session(None));
        h.tap(48);
        assert!(h.fix().is_none());
        h.event(DeviceEvent::Session(Some(session("new-session", 1000))));
        assert!(h.fix().is_none());
        h.tap(30);
        assert!(h.fix().is_some());
    }

    #[test]
    fn idle_and_repeat_invalidate_history() {
        let mut h = Harness::new();
        h.tap(30);
        h.now += Duration::from_millis(h.cfg.buffer_timeout_ms);
        assert!(h.fix().is_none());
        h.tap(30);
        h.key(1, 30, 2);
        assert!(h.fix().is_none());
    }

    #[test]
    fn abort_does_not_retain_old_or_interleaved_text() {
        let mut h = Harness::new();
        h.tap(30);
        assert!(h.fix().is_some());
        h.engine.during_fix(
            DeviceEvent::Key(KeyEvent {
                device_id: 1,
                code: 48,
                value: 1,
            }),
            &h.cfg,
            h.now,
        );
        h.key(1, 48, 0);
        assert!(h.fix().is_none());
    }

    const PRIVET_ON_EN: [u16; 6] = [34, 35, 48, 32, 20, 49];
    const HELLO: [u16; 5] = [35, 18, 38, 38, 24];

    const UID: u32 = 1000;

    fn session(id: &str, uid: u32) -> ActiveSession {
        ActiveSession {
            id: id.into(),
            uid: Some(uid),
        }
    }

    fn agent(layout: Option<Lang>) -> AgentState {
        AgentState {
            uid: UID,
            layout,
            window: Some("org.kde.kate".into()),
            focus: 1,
            field: Field::Text,
        }
    }

    impl Harness {
        fn on_layout(layout: Option<Lang>) -> Self {
            let mut h = Self::new();
            h.cfg.auto_switch = true;
            h.event(DeviceEvent::Session(Some(session("s1", UID))));
            h.event(DeviceEvent::Agent(Some(agent(layout))));
            h
        }
        fn type_wrong_word(&mut self) -> Option<PendingFix> {
            self.type_codes(&PRIVET_ON_EN);
            self.tap(keys::KEY_SPACE);
            self.ready()
        }
        fn type_codes(&mut self, codes: &[u16]) {
            for &code in codes {
                self.tap(code);
            }
        }
    }

    #[test]
    fn test_auto_wrong_word_then_space_schedules_word_with_space() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.tap(keys::KEY_SPACE);
        let fix = h.ready().unwrap();
        assert!(fix.auto);
        let codes: Vec<u16> = fix.strokes.iter().map(|stroke| stroke.code).collect();
        assert_eq!(codes, [&PRIVET_ON_EN[..], &[keys::KEY_SPACE]].concat());
    }

    #[test]
    fn test_auto_single_letter_alone_kept_before_fixed_word_joins_fix() {
        const F: u16 = 33;
        const A: u16 = 30;
        const ON_ON_EN: [u16; 3] = [36, 21, keys::KEY_SPACE];
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&[F, keys::KEY_SPACE]);
        assert!(h.ready().is_none());
        h.type_codes(&ON_ON_EN);
        let codes: Vec<u16> = h.ready().unwrap().strokes.iter().map(|s| s.code).collect();
        assert_eq!(codes, [&[F, keys::KEY_SPACE][..], &ON_ON_EN].concat());
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&[A, keys::KEY_SPACE]);
        h.type_codes(&ON_ON_EN);
        assert_eq!(h.ready().unwrap().strokes.len(), ON_ON_EN.len());
    }

    #[test]
    fn test_auto_exception_short_word_before_fix_not_joined() {
        const RU_ON_RU: [u16; 2] = [35, 18];
        const GIT_ON_RU: [u16; 3] = [34, 23, 20];
        let mut h = Harness::on_layout(Some(Lang::Ru));
        h.type_codes(&RU_ON_RU);
        h.tap(keys::KEY_SPACE);
        assert!(h.ready().is_none());
        h.type_codes(&GIT_ON_RU);
        h.tap(keys::KEY_SPACE);
        let codes: Vec<u16> = h.ready().unwrap().strokes.iter().map(|s| s.code).collect();
        assert_eq!(codes, [&GIT_ON_RU[..], &[keys::KEY_SPACE]].concat());
    }

    #[test]
    fn test_auto_right_word_unknown_layout_or_disabled_not_scheduled() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&HELLO);
        h.tap(keys::KEY_SPACE);
        assert!(h.ready().is_none());
        let mut h = Harness::on_layout(None);
        h.type_codes(&PRIVET_ON_EN);
        h.tap(keys::KEY_SPACE);
        assert!(h.ready().is_none());
        let mut h = Harness::on_layout(Some(Lang::En));
        h.cfg.auto_switch = false;
        h.type_codes(&PRIVET_ON_EN);
        h.tap(keys::KEY_SPACE);
        assert!(h.ready().is_none());
    }

    #[test]
    fn test_auto_next_key_before_space_release_extends_fix() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.key(1, keys::KEY_SPACE, 1);
        h.key(1, 19, 1);
        h.key(1, keys::KEY_SPACE, 0);
        assert!(h.ready().is_none());
        h.key(1, 19, 0);
        let fix = h.ready().unwrap();
        assert_eq!(fix.strokes.len(), PRIVET_ON_EN.len() + 2);
        assert_eq!(fix.strokes.last().map(|stroke| stroke.code), Some(19));
    }

    #[test]
    fn test_auto_backspace_or_held_space_cancels_fix() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.key(1, keys::KEY_SPACE, 1);
        h.key(1, keys::KEY_SPACE, 2);
        h.key(1, keys::KEY_SPACE, 0);
        assert!(h.ready().is_none());
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.key(1, keys::KEY_SPACE, 1);
        h.tap(keys::KEY_BACKSPACE);
        h.key(1, keys::KEY_SPACE, 0);
        assert!(h.ready().is_none());
    }

    #[test]
    fn test_layout_event_new_layout_forgets_history_same_keeps_it() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.tap(30);
        h.event(DeviceEvent::Agent(Some(agent(Some(Lang::En)))));
        assert!(h.fix().is_some());
        h.tap(30);
        h.event(DeviceEvent::Agent(Some(agent(Some(Lang::Ru)))));
        assert!(h.fix().is_none());
    }

    #[test]
    fn test_switched_toggles_layout_so_own_signal_keeps_history() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.tap(keys::KEY_SPACE);
        assert!(h.ready().is_some());
        h.engine.switched();
        h.event(DeviceEvent::Agent(Some(agent(Some(Lang::Ru)))));
        let undo = h.fix().unwrap();
        assert!(!undo.auto);
        assert_eq!(undo.strokes.len(), PRIVET_ON_EN.len() + 1);
    }

    #[test]
    fn test_auto_ignores_agent_of_another_user() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.event(DeviceEvent::Session(Some(session("s2", UID + 1))));
        assert_eq!(h.engine.layout(), None);
        assert!(h.type_wrong_word().is_none());
        h.event(DeviceEvent::Session(Some(session("s1", UID))));
        assert!(h.type_wrong_word().is_some());
    }

    #[test]
    fn test_auto_off_when_session_user_is_unknown() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.event(DeviceEvent::Session(Some(ActiveSession::unguarded())));
        assert!(h.type_wrong_word().is_none());
    }

    #[test]
    fn test_auto_skips_excluded_and_unknown_windows_but_hotkey_works() {
        for (window, fixed) in [
            (Some("org.kde.kate"), true),
            (Some("org.kde.konsole"), false),
            (Some("konsole"), false),
            (Some("konsole-notes"), true),
            (None, false),
        ] {
            let mut h = Harness::on_layout(Some(Lang::En));
            h.cfg.exclude_apps = vec!["konsole".into()];
            h.event(DeviceEvent::Agent(Some(AgentState {
                window: window.map(str::to_string),
                ..agent(Some(Lang::En))
            })));
            assert_eq!(h.type_wrong_word().is_some(), fixed, "{window:?}");
            assert!(h.fix().is_some(), "{window:?}");
        }
    }

    #[test]
    fn test_unknown_window_allowed_without_exclusions() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.cfg.exclude_apps.clear();
        h.event(DeviceEvent::Agent(Some(AgentState {
            window: None,
            ..agent(Some(Lang::En))
        })));
        assert!(h.type_wrong_word().is_some());
    }

    impl Harness {
        fn focus(&mut self, field: Field, window: Option<&str>) {
            self.event(DeviceEvent::Agent(Some(AgentState {
                field,
                window: window.map(str::to_string),
                ..agent(Some(Lang::En))
            })));
        }
    }

    #[test]
    fn test_password_field_keeps_nothing_and_ignores_every_hotkey() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.cfg.unknown_field_apps = vec!["kate".into()];
        h.focus(Field::Password, Some("org.kde.kate"));
        for phrase in [false, true] {
            assert!(h.type_wrong_word().is_none());
            h.type_codes(&PRIVET_ON_EN);
            assert!(h.engine.buffer.phrase().is_empty());
            if phrase {
                h.key(1, 125, 1);
            }
            h.tap(keys::KEY_INSERT);
            if phrase {
                h.key(1, 125, 0);
            }
            assert!(h.ready().is_none(), "{phrase}");
        }
        h.focus(Field::Text, Some("org.kde.kate"));
        assert!(h.fix().is_none());
        assert!(h.type_wrong_word().is_some());
    }

    #[test]
    fn test_entering_password_field_drops_history_and_scheduled_fix() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.focus(Field::Password, Some("org.kde.kate"));
        assert!(h.fix().is_none());
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.tap(keys::KEY_SPACE);
        h.focus(Field::Password, Some("org.kde.kate"));
        assert!(h.ready().is_none());
    }

    #[test]
    fn test_pause_works_in_password_field() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.focus(Field::Password, None);
        h.key(1, 125, 1);
        h.tap(119);
        h.key(1, 125, 0);
        assert!(h.engine.paused);
    }

    #[test]
    fn test_unknown_field_is_auto_fixed_only_in_listed_apps_but_hotkey_works() {
        for (window, auto) in [
            (Some("steam"), true),
            (Some("org.example.steam"), true),
            (Some("discord"), false),
            (Some("konsole"), false),
            (None, false),
        ] {
            let mut h = Harness::on_layout(Some(Lang::En));
            h.cfg.unknown_field_apps = vec!["steam".into(), "konsole".into()];
            h.focus(Field::Unknown, window);
            assert_eq!(h.type_wrong_word().is_some(), auto, "{window:?}");
            assert!(h.fix().is_some(), "{window:?}");
        }
    }

    #[test]
    fn test_hotkey_works_without_agent() {
        let mut h = Harness::new();
        h.type_codes(&PRIVET_ON_EN);
        assert!(h.fix().is_some());
    }

    #[test]
    fn test_only_layout_change_keeps_focus() {
        let h = Harness::on_layout(Some(Lang::En));
        let state = agent(Some(Lang::Ru));
        assert!(h.engine.same_focus(&state));
        for field in [Field::Unknown, Field::Password] {
            assert!(!h.engine.same_focus(&AgentState {
                field,
                ..state.clone()
            }));
        }
        assert!(!h.engine.same_focus(&AgentState { focus: 2, ..state }));
    }

    #[test]
    fn test_window_activation_forgets_history_even_for_same_class() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.type_codes(&PRIVET_ON_EN);
        h.event(DeviceEvent::Agent(Some(AgentState {
            focus: 2,
            ..agent(Some(Lang::En))
        })));
        assert!(h.fix().is_none());
    }

    #[test]
    fn test_agent_disconnect_disables_auto_until_it_returns() {
        let mut h = Harness::on_layout(Some(Lang::En));
        h.event(DeviceEvent::Agent(None));
        assert!(h.type_wrong_word().is_none());
        h.event(DeviceEvent::Agent(Some(agent(Some(Lang::En)))));
        assert!(h.type_wrong_word().is_some());
    }

    #[test]
    fn test_enter_and_tab_never_trigger_auto() {
        for code in [keys::KEY_ENTER, keys::KEY_TAB] {
            let mut h = Harness::on_layout(Some(Lang::En));
            h.type_codes(&PRIVET_ON_EN);
            h.tap(code);
            assert!(h.ready().is_none());
        }
    }
}
