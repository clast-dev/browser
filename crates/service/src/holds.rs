//! Input ownership (#813): one gesture at a time per tab. A connection that
//! leaves a key or the pointer button down (#817) owns the tab's input until
//! its last key goes up and the button with it; other
//! connections' input answers [`ErrorCode::InputBusy`] and reads still work.
//! An armed element picker refuses agent input too
//! ([`ErrorCode::PickerActive`]). Both refusals come before dispatch.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use clast_browser_engine::{Chord, HeldKey};
use clast_browser_protocol::{ErrorBody, ErrorCode, Op};
use tokio::task::AbortHandle;

/// A hold ends this long after its holder's last key press or release.
pub(crate) const HOLD_TIMEOUT: Duration = Duration::from_secs(30);

/// The tab's keys and pointer button one connection holds, keys in press
/// order.
struct Hold {
    /// Tells this hold from a later one on the same tab.
    id: u64,
    holder: u64,
    keys: Vec<HeldKey>,
    /// The left button is down (`Gesture::Down`).
    button: bool,
    /// Ends the hold at its deadline; replaced on each key press or release.
    timer: Option<AbortHandle>,
}

impl Hold {
    fn new(id: u64, holder: u64) -> Self {
        Hold {
            id,
            holder,
            keys: Vec::new(),
            button: false,
            timer: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.button
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(timer) = &self.timer {
            timer.abort();
        }
    }
}

/// Holds by the tab id clients use, as [`crate::lease::Leases`] keys them.
#[derive(Default)]
pub(crate) struct Holds {
    next_id: std::sync::atomic::AtomicU64,
    holds: std::sync::Mutex<HashMap<String, Hold>>,
    gates: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The drags running under the gates, for a takeover or pick to stop.
    pub(crate) gestures: Gestures,
}

impl Holds {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Hold>> {
        self.holds.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The tab's gate. A key press or release holds it from the record
    /// change to the engine call, and a release of the tab's keys holds it
    /// throughout, so an expiry never lands between a key's record and its
    /// press and leaves the key down untracked. Tabs never share one.
    pub(crate) fn gate(&self, tab: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        gates.entry(tab.to_owned()).or_default().clone()
    }

    /// Forgets the tab's gate: the tab is closed.
    pub(crate) fn drop_gate(&self, tab: &str) {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tab);
    }

    /// Fails when a connection other than `conn` holds keys in `tab`.
    pub(crate) fn check(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        match self.map().get(tab) {
            Some(h) if h.holder != conn => Err(busy(tab)),
            _ => Ok(()),
        }
    }

    /// Records `conn` as holding the key `name` in `tab`, before the engine
    /// presses it, so no other connection's input slips in between. The key
    /// is parsed with the modifiers already held. Fails when another
    /// connection holds the tab, the key is already held, or it is not a
    /// key (or with those modifiers is a chord `press` refuses).
    pub(crate) fn claim(&self, conn: u64, tab: &str, name: &str) -> Result<HeldKey, ErrorBody> {
        let mut map = self.map();
        let hold = map.get(tab);
        if hold.is_some_and(|h| h.holder != conn) {
            return Err(busy(tab));
        }
        let keys = hold.map_or(&[][..], |h| &h.keys);
        let modifiers = keys.iter().fold(0, |m, k| m | k.modifier);
        let key = HeldKey::parse(name, modifiers).map_err(bad_request)?;
        if keys.iter().any(|k| k.key.code == key.key.code) {
            return Err(bad_request(format!("{name:?} is already held in {tab}")));
        }
        self.hold_of(&mut map, conn, tab).keys.push(key.clone());
        Ok(key)
    }

    /// The tab's hold, started for `conn` when there is none.
    fn hold_of<'a>(
        &self,
        map: &'a mut HashMap<String, Hold>,
        conn: u64,
        tab: &str,
    ) -> &'a mut Hold {
        map.entry(tab.to_owned()).or_insert_with(|| {
            let id = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Hold::new(id, conn)
        })
    }

    /// Records `conn` as holding the pointer button in `tab`, before the
    /// engine presses it. Fails when another connection holds the tab or
    /// the button is already down.
    pub(crate) fn claim_button(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        let mut map = self.map();
        match map.get(tab) {
            Some(h) if h.holder != conn => return Err(busy(tab)),
            Some(h) if h.button => {
                return Err(bad_request(format!(
                    "the pointer button is already down in {tab}; release it with up first"
                )));
            }
            _ => {}
        }
        self.hold_of(&mut map, conn, tab).button = true;
        Ok(())
    }

    /// Takes the button back from the record: it was released, or never
    /// went down. The hold ends with its last key.
    pub(crate) fn forget_button(&self, tab: &str) {
        let mut map = self.map();
        if let Some(hold) = map.get_mut(tab) {
            hold.button = false;
            if hold.is_empty() {
                map.remove(tab);
            }
        }
    }

    /// Fails when `gesture` is refused given the button `conn` holds in
    /// `tab`: `up` with none down, and a click, hover or drag with one down
    /// (they press or move it on their own).
    pub(crate) fn check_gesture(
        &self,
        conn: u64,
        tab: &str,
        gesture: &clast_browser_protocol::Gesture,
    ) -> Result<(), ErrorBody> {
        self.check(conn, tab)?;
        use clast_browser_protocol::Gesture;
        match gesture {
            Gesture::Up { .. } if !self.button_down(tab) => Err(bad_request(format!(
                "the pointer button is not down in {tab}"
            ))),
            Gesture::Click { .. } | Gesture::Hover { .. } | Gesture::Drag { .. } => {
                self.check_button_up(tab)
            }
            _ => Ok(()),
        }
    }

    fn button_down(&self, tab: &str) -> bool {
        self.map().get(tab).is_some_and(|h| h.button)
    }

    /// Fails while the pointer button is down in `tab`: a click, hover or
    /// drag would press or move it on its own, behind the hold's back.
    pub(crate) fn check_button_up(&self, tab: &str) -> Result<(), ErrorBody> {
        if self.button_down(tab) {
            return Err(bad_request(format!(
                "the pointer button is down in {tab}; use move and up until it is released"
            )));
        }
        Ok(())
    }

    /// Fails when `conn`, holding keys in `tab`, presses a chord that with
    /// its held modifiers is one `press` refuses, or whose key it holds
    /// itself (the press would end that hold behind the record's back).
    pub(crate) fn check_press(&self, conn: u64, tab: &str, chord: &Chord) -> Result<(), ErrorBody> {
        let map = self.map();
        let Some(hold) = map.get(tab).filter(|h| h.holder == conn) else {
            return Ok(());
        };
        chord
            .check_held(hold.keys.iter().fold(0, |m, k| m | k.modifier))
            .map_err(bad_request)?;
        if hold
            .keys
            .iter()
            .any(|k| k.modifier == 0 && k.key.code == chord.key.code)
        {
            return Err(bad_request(format!(
                "{chord} is held down in {tab}; release it with key_up before pressing it"
            )));
        }
        Ok(())
    }

    /// The key `conn` holds in `tab` that `name` names, as it went down.
    pub(crate) fn find(&self, conn: u64, tab: &str, name: &str) -> Result<HeldKey, ErrorBody> {
        self.check(conn, tab)?;
        let code = HeldKey::parse(name, 0).map_err(bad_request)?.key.code;
        self.map()
            .get(tab)
            .and_then(|h| h.keys.iter().find(|k| k.key.code == code))
            .cloned()
            .ok_or_else(|| bad_request(format!("{name:?} is not held in {tab}")))
    }

    /// Takes `key` back from the record: it was released, or never went
    /// down. The hold ends with its last key and button.
    pub(crate) fn forget(&self, tab: &str, key: &HeldKey) {
        let mut map = self.map();
        if let Some(hold) = map.get_mut(tab) {
            hold.keys.retain(|k| k != key);
            if hold.is_empty() {
                map.remove(tab);
            }
        }
    }

    /// Replaces the tab's deadline timer; `timer` is stopped when the tab
    /// has no hold.
    pub(crate) fn set_timer(&self, tab: &str, timer: AbortHandle) {
        match self.map().get_mut(tab) {
            Some(hold) => {
                if let Some(old) = hold.timer.replace(timer) {
                    old.abort();
                }
            }
            None => timer.abort(),
        }
    }

    /// The id of the hold on `tab`, to release that hold and no later one.
    pub(crate) fn id_of(&self, tab: &str) -> Option<u64> {
        self.map().get(tab).map(|h| h.id)
    }

    /// Whether the tab has a hold that `only` still names.
    pub(crate) fn matches(&self, tab: &str, only: Only) -> bool {
        self.map().get(tab).is_some_and(|h| match only {
            Only::Any => true,
            Only::Holder(conn) => h.holder == conn,
            Only::Hold(id) => h.id == id,
        })
    }

    /// Drops the tab's record, its keys released or its tab gone.
    pub(crate) fn remove(&self, tab: &str) {
        self.map().remove(tab);
    }

    /// The tabs `conn` holds keys in, in id order.
    pub(crate) fn held_by(&self, conn: u64) -> Vec<String> {
        let mut tabs: Vec<String> = self
            .map()
            .iter()
            .filter(|(_, h)| h.holder == conn)
            .map(|(tab, _)| tab.clone())
            .collect();
        tabs.sort();
        tabs
    }
}

/// The gesture running in each tab (a drag: one call, many events), and the
/// takeovers and picks waiting to stop it. A gesture runs under its tab's
/// gate, so a tab has at most one; a takeover or pick stops it before it
/// waits for the gate, so the person's lease or picker never waits for the
/// rest of a long path.
#[derive(Default)]
pub(crate) struct Gestures(std::sync::Mutex<HashMap<String, Gesture>>);

#[derive(Default)]
struct Gesture {
    /// Tells this gesture from a later one on the same tab.
    next: u64,
    /// The running gesture's id, and what tells it to stop.
    running: Option<(u64, tokio::sync::watch::Sender<bool>)>,
    /// Takeovers and picks between their stop and their lease or arm: a
    /// gesture that starts meanwhile (it was ahead of them at the gate)
    /// stops at once.
    stopping: usize,
}

impl Gestures {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Gesture>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `work`, the gesture's engine call, in `tab` until it ends or a
    /// [`Gestures::stop`] stops it: then `work` is dropped at its next
    /// event and this is `None`. The engine releases what a dropped call
    /// pressed before any later call reaches the page. The caller holds the
    /// tab's gate.
    pub(crate) async fn run<T>(&self, tab: &str, work: impl Future<Output = T>) -> Option<T> {
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let id = {
            let mut map = self.map();
            let slot = map.entry(tab.to_owned()).or_default();
            if slot.stopping > 0 {
                return None;
            }
            slot.next += 1;
            slot.running = Some((slot.next, stop));
            slot.next
        };
        let _running = Running {
            gestures: self,
            tab,
            id,
        };
        tokio::select! {
            // A gesture that finished as the stop came is done, not stopped.
            biased;
            done = work => Some(done),
            Ok(_) = stopped.wait_for(|s| *s) => None,
        }
    }

    /// Stops the gesture running in `tab`, and any that starts there until
    /// the guard drops. The caller then waits for the tab's gate.
    pub(crate) fn stop<'a>(&'a self, tab: &'a str) -> Stopping<'a> {
        let mut map = self.map();
        let slot = map.entry(tab.to_owned()).or_default();
        slot.stopping += 1;
        if let Some((_, stop)) = &slot.running {
            stop.send_replace(true);
        }
        Stopping {
            gestures: self,
            tab,
        }
    }

    /// Drops the tab's record when nothing runs or waits there any more.
    fn tidy(map: &mut HashMap<String, Gesture>, tab: &str) {
        if map
            .get(tab)
            .is_some_and(|g| g.running.is_none() && g.stopping == 0)
        {
            map.remove(tab);
        }
    }
}

/// Clears its gesture from the record when the gesture ends.
struct Running<'a> {
    gestures: &'a Gestures,
    tab: &'a str,
    id: u64,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut map = self.gestures.map();
        if let Some(slot) = map.get_mut(self.tab)
            && slot.running.as_ref().is_some_and(|(id, _)| *id == self.id)
        {
            slot.running = None;
        }
        Gestures::tidy(&mut map, self.tab);
    }
}

/// Keeps gestures in its tab stopped until it drops.
pub(crate) struct Stopping<'a> {
    gestures: &'a Gestures,
    tab: &'a str,
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        let mut map = self.gestures.map();
        if let Some(slot) = map.get_mut(self.tab) {
            slot.stopping -= 1;
        }
        Gestures::tidy(&mut map, self.tab);
    }
}

/// Which hold a release is for: it may run after the hold it was meant for
/// ended and another began.
#[derive(Clone, Copy)]
pub(crate) enum Only {
    Any,
    /// Whatever hold this connection has.
    Holder(u64),
    /// This hold, by [`Holds::id_of`].
    Hold(u64),
}

/// Tabs whose element picker is armed, and the connection that armed each
/// (the person's: the shell). Input from any other connection is the
/// agent's, and is refused while the picker runs.
#[derive(Default)]
pub(crate) struct Pickers(std::sync::Mutex<(u64, HashMap<String, Arm>)>);

/// One armed pick.
struct Arm {
    conn: u64,
    /// Tells this pick from a later one on the same tab.
    id: u64,
    /// The engine's start returned: from here on, an engine that reports no
    /// pick on the tab means this one ended.
    started: bool,
}

impl Pickers {
    fn map(&self) -> std::sync::MutexGuard<'_, (u64, HashMap<String, Arm>)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Arms `tab` for `conn` and returns the pick's id; `None`, and the
    /// first owner stays, when it was armed already.
    pub(crate) fn arm(&self, conn: u64, tab: &str) -> Option<u64> {
        let (next, map) = &mut *self.map();
        match map.entry(tab.to_owned()) {
            std::collections::hash_map::Entry::Occupied(_) => None,
            std::collections::hash_map::Entry::Vacant(v) => {
                *next += 1;
                v.insert(Arm {
                    conn,
                    id: *next,
                    started: false,
                });
                Some(*next)
            }
        }
    }

    /// The engine started pick `id` on `tab`.
    pub(crate) fn started(&self, tab: &str, id: u64) {
        if let Some(arm) = self.map().1.get_mut(tab).filter(|a| a.id == id) {
            arm.started = true;
        }
    }

    /// The id of the pick armed on `tab`, and whether its start returned.
    pub(crate) fn arm_of(&self, tab: &str) -> Option<(u64, bool)> {
        self.map().1.get(tab).map(|a| (a.id, a.started))
    }

    pub(crate) fn is_armed(&self, tab: &str) -> bool {
        self.map().1.contains_key(tab)
    }

    /// The tabs `conn` armed, in id order.
    pub(crate) fn armed_by(&self, conn: u64) -> Vec<String> {
        let mut tabs: Vec<String> = self
            .map()
            .1
            .iter()
            .filter(|(_, a)| a.conn == conn)
            .map(|(tab, _)| tab.clone())
            .collect();
        tabs.sort();
        tabs
    }

    /// The started picks, by tab and id.
    pub(crate) fn running(&self) -> Vec<(String, u64)> {
        let map = self.map();
        map.1
            .iter()
            .filter(|(_, a)| a.started)
            .map(|(tab, a)| (tab.clone(), a.id))
            .collect()
    }

    pub(crate) fn owned_by(&self, conn: u64, tab: &str) -> bool {
        self.map().1.get(tab).is_some_and(|a| a.conn == conn)
    }

    pub(crate) fn disarm(&self, tab: &str) {
        self.map().1.remove(tab);
    }

    /// Disarms `tab` when pick `id` is still the one armed there.
    pub(crate) fn disarm_if(&self, tab: &str, id: u64) {
        let map = &mut self.map().1;
        if map.get(tab).is_some_and(|a| a.id == id) {
            map.remove(tab);
        }
    }

    pub(crate) fn clear(&self) {
        self.map().1.clear();
    }

    pub(crate) fn check(&self, conn: u64, tab: &str) -> Result<(), ErrorBody> {
        match self.map().1.get(tab) {
            Some(arm) if arm.conn != conn => Err(picker_active(tab)),
            _ => Ok(()),
        }
    }

    /// Fails when a connection other than `conn` armed a picker in any tab.
    pub(crate) fn check_none_armed(&self, conn: u64) -> Result<(), ErrorBody> {
        let map = self.map();
        let armed = map
            .1
            .iter()
            .filter(|(_, a)| a.conn != conn)
            .map(|(tab, _)| tab)
            .min();
        match armed {
            Some(tab) => Err(picker_active(tab)),
            None => Ok(()),
        }
    }
}

fn picker_active(tab: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::PickerActive,
        message: format!("the element picker is active in tab {tab}; input waits until it ends"),
    }
}

/// Operations that send input to a tab's page.
pub(crate) fn is_input(op: &Op) -> bool {
    matches!(
        op,
        Op::Click { .. }
            | Op::Type { .. }
            | Op::Press { .. }
            | Op::Fill { .. }
            | Op::FillLogin { .. }
            | Op::SelectOption { .. }
            | Op::Paste { .. }
            | Op::Upload { .. }
            | Op::Pointer { .. }
            | Op::AnswerDialog { .. }
            | Op::KeyDown { .. }
            | Op::KeyUp { .. }
    )
}

/// A drag a takeover or pick stopped, sent over the `input` path.
pub(crate) fn interrupted(tab: &str, input: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::Interrupted,
        message: format!(
            "a person took tab {tab} or started a pick during the drag; it stopped after the \
             event in flight and the button was released where the pointer was. Take a new \
             look before retrying (input: {input})"
        ),
    }
}

fn busy(tab: &str) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::InputBusy,
        message: format!(
            "another connection holds keys or the pointer button down in tab {tab}; wait until it releases them"
        ),
    }
}

fn bad_request(message: String) -> ErrorBody {
    ErrorBody {
        code: ErrorCode::BadRequest,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hold_belongs_to_one_connection_until_its_last_key_goes_up() {
        let holds = Holds::default();
        let shift = holds.claim(1, "t1", "Shift").unwrap();
        let a = holds.claim(1, "t1", "a").unwrap();
        assert_eq!(a.key.key, "A", "the held Shift shapes the key");
        assert_eq!(holds.check(2, "t1").unwrap_err().code, ErrorCode::InputBusy);
        assert!(holds.check(2, "t2").is_ok() && holds.check(1, "t1").is_ok());
        assert_eq!(
            holds.claim(2, "t1", "b").unwrap_err().code,
            ErrorCode::InputBusy
        );

        holds.forget("t1", &a);
        assert!(holds.matches("t1", Only::Any));
        assert_eq!(holds.find(1, "t1", "shift").unwrap(), shift);
        holds.forget("t1", &shift);
        assert!(holds.check(2, "t1").is_ok(), "the last key went up");
    }

    #[test]
    fn the_button_joins_the_hold_and_the_hold_ends_with_its_last_key_and_button() {
        use clast_browser_protocol::Gesture;
        let holds = Holds::default();
        let (up, mv) = (
            Gesture::Up { x: 0.0, y: 0.0 },
            Gesture::Move { x: 0.0, y: 0.0 },
        );
        assert_eq!(
            holds.check_gesture(1, "t1", &up).unwrap_err().code,
            ErrorCode::BadRequest
        );
        assert!(holds.check_gesture(1, "t1", &mv).is_ok());

        let shift = holds.claim(1, "t1", "Shift").unwrap();
        holds.claim_button(1, "t1").unwrap();
        assert_eq!(
            holds.claim_button(1, "t1").unwrap_err().code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            holds.claim_button(2, "t1").unwrap_err().code,
            ErrorCode::InputBusy
        );
        assert!(holds.check_gesture(1, "t1", &up).is_ok());
        let click = Gesture::Click { x: 0.0, y: 0.0 };
        assert_eq!(
            holds.check_gesture(1, "t1", &click).unwrap_err().code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            holds.check_gesture(2, "t1", &mv).unwrap_err().code,
            ErrorCode::InputBusy
        );
        holds.forget("t1", &shift);
        assert!(holds.matches("t1", Only::Holder(1)), "the button remains");
        holds.forget_button("t1");
        assert!(!holds.matches("t1", Only::Any));

        holds.claim_button(2, "t2").unwrap();
        holds.claim(2, "t2", "a").unwrap();
        holds.forget_button("t2");
        assert!(holds.matches("t2", Only::Holder(2)), "the key remains");
    }

    #[test]
    fn a_held_key_cannot_go_down_twice_or_up_unheld_or_make_a_clipboard_chord() {
        let holds = Holds::default();
        holds.claim(1, "t1", "Meta").unwrap();
        for bad in ["Meta", "c", "V", "nope"] {
            let err = holds.claim(1, "t1", bad).unwrap_err();
            assert_eq!(err.code, ErrorCode::BadRequest, "{bad}");
        }
        assert_eq!(
            holds.find(1, "t1", "a").unwrap_err().code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            holds.find(2, "t1", "Meta").unwrap_err().code,
            ErrorCode::InputBusy
        );
        assert_eq!(holds.held_by(1), ["t1"]);
        assert!(holds.held_by(2).is_empty());
    }

    #[test]
    fn a_release_meant_for_one_hold_leaves_a_later_one_alone() {
        let holds = Holds::default();
        holds.claim(1, "t1", "Shift").unwrap();
        let first = holds.id_of("t1").unwrap();
        assert!(holds.matches("t1", Only::Holder(1)) && holds.matches("t1", Only::Hold(first)));
        holds.remove("t1");
        holds.claim(2, "t1", "Shift").unwrap();
        assert!(
            !holds.matches("t1", Only::Holder(1)),
            "another connection's now"
        );
        assert!(!holds.matches("t1", Only::Hold(first)), "another hold");
        assert!(holds.matches("t1", Only::Any));
    }

    #[test]
    fn every_input_operation_is_checked() {
        let tab = || "t1".to_owned();
        let ops = [
            Op::Click {
                tab: tab(),
                r#ref: "e1".into(),
            },
            Op::Type {
                tab: tab(),
                r#ref: "e1".into(),
                text: String::new(),
            },
            Op::Press {
                tab: tab(),
                r#ref: None,
                key: "a".into(),
            },
            Op::Fill {
                tab: tab(),
                r#ref: "e1".into(),
                text: String::new(),
            },
            Op::Pointer {
                tab: tab(),
                r#ref: "e1".into(),
                gesture: clast_browser_protocol::Gesture::Hover { x: 0.0, y: 0.0 },
                origin: Default::default(),
                unit: Default::default(),
                observation: None,
            },
            Op::KeyDown {
                tab: tab(),
                key: "a".into(),
            },
            Op::KeyUp {
                tab: tab(),
                key: "a".into(),
            },
        ];
        assert!(ops.iter().all(is_input));
        assert!(!is_input(&Op::Snapshot {
            tab: tab(),
            scope: Default::default()
        }));
    }

    #[tokio::test]
    async fn a_stop_ends_the_running_gesture_and_any_that_starts_before_it_lets_go() {
        let gestures = Gestures::default();
        assert_eq!(gestures.run("t1", async { 1 }).await, Some(1));
        assert!(
            gestures.map().is_empty(),
            "a finished gesture leaves no record"
        );

        let running = gestures.run("t1", std::future::pending::<()>());
        let stopping = async {
            tokio::task::yield_now().await;
            gestures.stop("t1")
        };
        let (stopped, guard) = tokio::join!(running, stopping);
        assert_eq!(stopped, None);
        // Ahead of the stop at the gate: stopped before its first event.
        let mut started = false;
        let queued = gestures.run("t1", async { started = true });
        assert_eq!(queued.await, None);
        assert!(!started);
        assert_eq!(
            gestures.run("t2", async { 2 }).await,
            Some(2),
            "other tabs run"
        );
        drop(guard);
        assert!(gestures.map().is_empty());
        assert_eq!(gestures.run("t1", async { 3 }).await, Some(3));
    }

    #[test]
    fn the_picker_refuses_every_connection_but_the_one_that_armed_it() {
        let pickers = Pickers::default();
        let first = pickers.arm(7, "t1");
        assert!(first.is_some() && pickers.arm(7, "t1").is_none());
        assert!(pickers.arm(8, "t1").is_none(), "a second arm is refused");
        assert!(pickers.check(7, "t1").is_ok(), "the first owner stays");
        assert!(pickers.check(8, "t1").is_err());
        assert_eq!(
            pickers.check(1, "t1").unwrap_err().code,
            ErrorCode::PickerActive
        );
        assert!(pickers.check(7, "t1").is_ok() && pickers.check(1, "t2").is_ok());
        pickers.disarm("t1");
        assert!(pickers.check(1, "t1").is_ok());
    }

    #[test]
    fn only_a_started_pick_is_running_and_a_stale_id_disarms_nothing() {
        let pickers = Pickers::default();
        let first = pickers.arm(7, "t1").unwrap();
        assert!(pickers.running().is_empty(), "not started yet");
        pickers.started("t1", first);
        assert_eq!(pickers.running(), vec![("t1".to_owned(), first)]);
        pickers.disarm("t1");
        let second = pickers.arm(7, "t1").unwrap();
        pickers.disarm_if("t1", first);
        assert!(pickers.is_armed("t1"), "the later pick stays armed");
        pickers.disarm_if("t1", second);
        assert!(!pickers.is_armed("t1"));
    }
}
