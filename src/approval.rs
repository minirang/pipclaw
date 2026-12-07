//! Approval requests from the PreToolUse hook: the IPC handler, the pending
//! queue the UI renders, and the rules for which clicks count.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui::{self, ViewportCommand};

use crate::ipc::{Decision, Request, Response};

/// An approval request waiting for the user. Dropping it without replying
/// counts as Deny (the handler sees a disconnected channel).
pub struct PendingApproval {
    pub tool_name: String,
    pub summary: String,
    pub matched_rule: String,
    /// What the action is for, in a few words (may be empty).
    pub purpose: String,
    /// When the hook's request arrived; the hook gives up `approval_timeout` later.
    pub received_at: Instant,
    reply: Sender<Decision>,
    /// Set by the handler once it stopped waiting (timeout), so the UI drops it.
    expired: Arc<AtomicBool>,
}

/// Minimum time an approval must be the front item before `[Allow]` counts,
/// so a click aimed at the previous item cannot approve a new one.
const ALLOW_CLICK_DELAY: Duration = Duration::from_millis(500);

/// Whether an `[Allow]` click is accepted. `synthetic` marks injected input
/// (`platform::last_input_was_synthetic`); such clicks never approve.
pub fn allow_click_accepted(shown_at: Instant, now: Instant, synthetic: bool) -> bool {
    !synthetic && now.saturating_duration_since(shown_at) >= ALLOW_CLICK_DELAY
}

/// Whether an `[Allow]` activation came from real input: a primary pointer
/// click or Enter/Space on the focused button. An AccessKit `Click` request
/// (UI Automation `Invoke`, which produces no mouse/key event and so bypasses
/// the injected-input hooks) never counts, even alongside other input.
pub fn allow_activation_from_input(pointer_click: bool, focused_key: bool, accesskit_click: bool) -> bool {
    (pointer_click || focused_key) && !accesskit_click
}

/// FIFO of pending approvals. Each item gets a sequence number; decisions are
/// applied only to the item they were rendered for, and only while it is the front.
#[derive(Default)]
pub struct ApprovalQueue {
    items: VecDeque<(u64, PendingApproval)>,
    next_seq: u64,
    /// When the current front item became the front.
    shown_at: Option<Instant>,
    /// Focus `[Block]` on the next render.
    pub focus_deny: bool,
}

impl ApprovalQueue {
    fn front_changed(&mut self, now: Instant) {
        self.shown_at = self.items.front().map(|_| now);
        self.focus_deny = self.shown_at.is_some();
    }

    pub fn push(&mut self, p: PendingApproval, now: Instant) {
        self.items.push_back((self.next_seq, p));
        self.next_seq += 1;
        if self.items.len() == 1 {
            self.front_changed(now);
        }
    }

    /// Drop items the IPC handler already gave up on.
    pub fn prune_expired(&mut self, now: Instant) {
        let before = self.front_seq();
        self.items.retain(|(_, a)| !a.expired.load(Ordering::SeqCst));
        if self.front_seq() != before {
            self.front_changed(now);
        }
    }

    /// Whether `[Allow]` on the front item would be accepted now (ignoring
    /// injected input), so the button can look disabled until then.
    pub fn allow_ready(&self, now: Instant) -> bool {
        self.shown_at.is_some_and(|t| allow_click_accepted(t, now, false))
    }

    pub fn front_seq(&self) -> Option<u64> {
        self.items.front().map(|(s, _)| *s)
    }

    pub fn front(&self) -> Option<&PendingApproval> {
        self.items.front().map(|(_, a)| a)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Answer Block to everything waiting (the user stopped the task).
    pub fn deny_all(&mut self, now: Instant) {
        for (_, a) in self.items.drain(..) {
            let _ = a.reply.send(Decision::Deny);
        }
        self.front_changed(now);
    }

    /// Apply `decision` to item `seq` if it is still the front (and, for Allow,
    /// has been shown long enough). Returns the answered item.
    pub fn answer(&mut self, seq: u64, decision: Decision, now: Instant, synthetic: bool) -> Option<PendingApproval> {
        if self.front_seq() != Some(seq) {
            return None;
        }
        if decision == Decision::Allow && !allow_click_accepted(self.shown_at?, now, synthetic) {
            return None;
        }
        let (_, a) = self.items.pop_front()?;
        let _ = a.reply.send(decision);
        self.front_changed(now);
        Some(a)
    }
}

impl PendingApproval {
    /// A detached item for UI previews; its decision goes nowhere.
    #[cfg(feature = "shot")]
    pub fn preview(tool_name: &str, summary: &str, matched_rule: &str) -> Self {
        PendingApproval {
            tool_name: tool_name.into(),
            summary: summary.into(),
            matched_rule: matched_rule.into(),
            purpose: String::new(),
            received_at: Instant::now(),
            reply: mpsc::channel().0,
            expired: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub enum GuiMsg {
    Approval(PendingApproval),
    Notify(String),
}

/// Shared between the IPC handler thread and the UI.
#[derive(Clone)]
pub struct Waker {
    pub(crate) ctx: Arc<OnceLock<egui::Context>>,
    pub(crate) visible: Arc<AtomicBool>,
    /// Where the window was before it was moved off screen for a screenshot.
    pub(crate) parked: Arc<Mutex<Parked>>,
    /// The other app's window that had focus when an approval popped up, so
    /// focus can go back to it once the user answers (0 = none).
    pub(crate) prev_foreground: Arc<AtomicIsize>,
}

impl Waker {
    pub fn new(visible: bool) -> Waker {
        Waker {
            ctx: Arc::new(OnceLock::new()),
            visible: Arc::new(AtomicBool::new(visible)),
            parked: Arc::new(Mutex::new(Parked::default())),
            prev_foreground: Arc::new(AtomicIsize::new(0)),
        }
    }
}

/// Off-screen bookkeeping for screenshots.
#[derive(Debug, Default)]
pub(crate) struct Parked {
    /// Where to put the window back, while it is off screen.
    pub(crate) at: Option<egui::Pos2>,
    /// Counts parkings, so a late safety timer can't undo a newer one.
    generation: u64,
    /// Last on-screen position the window was put back at.
    home: Option<egui::Pos2>,
}

/// Off-screen parking spot, far beyond any real display.
const AWAY: f32 = -32000.0;
/// The window comes back by itself after this, even if the "show again"
/// message never arrives (the screen tool was killed mid-screenshot).
const PARK_LIMIT: Duration = Duration::from_secs(4);

impl Parked {
    /// Park, given where the window is now. A position that is itself off
    /// screen is stale (the window was put back a moment ago and the move
    /// hasn't been reported yet), so the last known home is used instead.
    /// Returns the new generation, or `None` if there is nowhere to return to.
    fn park(&mut self, now: egui::Pos2) -> Option<u64> {
        if self.at.is_some() {
            return None;
        }
        let home = if now.x < AWAY / 2.0 || now.y < AWAY / 2.0 { self.home? } else { now };
        self.at = Some(home);
        self.generation += 1;
        Some(self.generation)
    }

    /// Where to put the window back (if parked as `generation`, or any parking for `None`).
    fn unpark(&mut self, generation: Option<u64>) -> Option<egui::Pos2> {
        if generation.is_some_and(|g| g != self.generation) {
            return None;
        }
        let p = self.at.take()?;
        self.home = Some(p);
        Some(p)
    }
}

impl Waker {
    fn repaint(&self) {
        if let Some(c) = self.ctx.get() {
            c.request_repaint();
        }
    }
    /// Hide the window for a screenshot, or bring it back if it was showing
    /// before. The user's own hidden/visible choice (`visible`) is kept.
    /// The window is moved off screen rather than hidden: showing a window
    /// again activates it, which would steal the keyboard from the app
    /// Claude is working in. Moving it does not.
    fn set_hidden(&self, hidden: bool) {
        let Some(c) = self.ctx.get() else { return };
        let mut parked = self.parked.lock().unwrap_or_else(|e| e.into_inner());
        if hidden {
            if !self.visible.load(Ordering::Relaxed) {
                return;
            }
            let Some(r) = c.input(|i| i.viewport().outer_rect) else { return };
            let Some(generation) = parked.park(r.min) else { return };
            c.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(AWAY, AWAY)));
            c.request_repaint();
            drop(parked);
            // Safety net: come back even if nobody says so.
            let me = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(PARK_LIMIT);
                me.unpark(Some(generation));
            });
            // Give the compositor a moment to take the window off screen.
            std::thread::sleep(Duration::from_millis(150));
        } else {
            drop(parked);
            self.unpark(None);
        }
    }

    fn unpark(&self, generation: Option<u64>) {
        let Some(c) = self.ctx.get() else { return };
        let p = self.parked.lock().unwrap_or_else(|e| e.into_inner()).unpark(generation);
        if let Some(p) = p {
            c.send_viewport_cmd(ViewportCommand::OuterPosition(p));
            c.request_repaint();
        }
    }

    /// Show and focus the window even if it was hidden with the hotkey.
    fn show(&self) {
        self.visible.store(true, Ordering::Relaxed);
        self.set_hidden(false);
        if let Some(fg) = crate::platform::foreground_other_window() {
            let _ = self.prev_foreground.compare_exchange(0, fg, Ordering::SeqCst, Ordering::SeqCst);
        }
        if let Some(c) = self.ctx.get() {
            c.send_viewport_cmd(ViewportCommand::Visible(true));
            c.send_viewport_cmd(ViewportCommand::Focus);
            c.request_repaint();
        }
    }
}

/// IPC handler for the GUI: forwards approvals to the UI and blocks until the
/// user answers, the UI goes away (Deny) or `timeout` passes (Deny).
pub fn ipc_handler(
    tx: Sender<GuiMsg>,
    waker: Waker,
    timeout: Duration,
) -> impl Fn(Request) -> Option<Response> + Send + Sync + 'static {
    let pending = AtomicUsize::new(0);
    move |req| match req {
        Request::Approval { id, tool_name, summary, matched_rule, purpose } => {
            pending.fetch_add(1, Ordering::SeqCst);
            let (reply, reply_rx) = mpsc::channel();
            let expired = Arc::new(AtomicBool::new(false));
            let item = PendingApproval {
                tool_name,
                summary,
                matched_rule,
                purpose,
                received_at: Instant::now(),
                reply,
                expired: expired.clone(),
            };
            let decision = if tx.send(GuiMsg::Approval(item)).is_ok() {
                waker.show();
                // Disconnected (UI dropped it / app closed) or timed out → Deny.
                reply_rx.recv_timeout(timeout).unwrap_or(Decision::Deny)
            } else {
                Decision::Deny
            };
            expired.store(true, Ordering::SeqCst);
            waker.repaint();
            pending.fetch_sub(1, Ordering::SeqCst);
            Some(Response::Decision { id, decision })
        }
        Request::Notify { text } => {
            let _ = tx.send(GuiMsg::Notify(text));
            waker.repaint();
            None
        }
        Request::ActionCheck => {
            Some(Response::ActionCheck { allowed: pending.load(Ordering::SeqCst) == 0 })
        }
        Request::SetHidden { hidden } => {
            waker.set_hidden(hidden);
            Some(Response::Ack)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::Receiver;

    fn handler_setup(timeout: Duration) -> (impl Fn(Request) -> Option<Response> + Send + Sync + 'static, Receiver<GuiMsg>, Waker) {
        let (tx, rx) = mpsc::channel();
        let waker = Waker::new(false);
        (ipc_handler(tx, waker.clone(), timeout), rx, waker)
    }
    fn approval(id: u64) -> Request {
        Request::Approval { id, tool_name: "Bash".into(), summary: "rm a".into(), matched_rule: "r".into(), purpose: String::new() }
    }

    #[test]
    fn parking_never_loses_the_window() {
        let mut p = Parked::default();
        let home = egui::pos2(100.0, 50.0);
        let g1 = p.park(home).unwrap();
        assert!(p.park(home).is_none(), "already parked");
        assert_eq!(p.unpark(None), Some(home));
        // Hidden again before the move back was reported: the stale
        // off-screen position must not become the place to return to.
        let g2 = p.park(egui::pos2(AWAY, AWAY)).unwrap();
        assert_eq!(p.unpark(Some(g1)), None, "an old safety timer does nothing");
        assert_eq!(p.unpark(Some(g2)), Some(home));
        assert_eq!(p.unpark(None), None, "nothing to undo");
        // Never shown on screen yet and already off screen: don't park at all.
        assert_eq!(Parked::default().park(egui::pos2(AWAY, AWAY)), None);
    }

    #[test]
    fn approval_waits_for_ui_reply() {
        let (h, rx, waker) = handler_setup(Duration::from_secs(10));
        let h = Arc::new(h);
        let h2 = h.clone();
        let t = std::thread::spawn(move || h2(approval(5)));
        let GuiMsg::Approval(p) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else { panic!() };
        assert_eq!((p.tool_name.as_str(), p.summary.as_str(), p.matched_rule.as_str()), ("Bash", "rm a", "r"));
        // `pending` is bumped before the item is sent, so this is ordered.
        assert_eq!(h(Request::ActionCheck), Some(Response::ActionCheck { allowed: false }));
        p.reply.send(Decision::Allow).unwrap();
        assert_eq!(t.join().unwrap(), Some(Response::Decision { id: 5, decision: Decision::Allow }));
        // `show()` runs after the send, so only the join orders it before this check.
        assert!(waker.visible.load(Ordering::Relaxed), "window flagged visible");
        assert_eq!(h(Request::ActionCheck), Some(Response::ActionCheck { allowed: true }));
    }
    #[test]
    fn dropped_approval_denies() {
        let (h, rx, _) = handler_setup(Duration::from_secs(10));
        let t = std::thread::spawn(move || h(approval(6)));
        drop(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert_eq!(t.join().unwrap(), Some(Response::Decision { id: 6, decision: Decision::Deny }));
    }
    #[test]
    fn closed_ui_denies() {
        let (h, rx, _) = handler_setup(Duration::from_secs(10));
        drop(rx);
        assert_eq!(h(approval(7)), Some(Response::Decision { id: 7, decision: Decision::Deny }));
    }
    #[test]
    fn approval_timeout_denies_and_expires() {
        let (h, rx, _) = handler_setup(Duration::from_millis(200));
        assert_eq!(h(approval(8)), Some(Response::Decision { id: 8, decision: Decision::Deny }));
        let GuiMsg::Approval(p) = rx.try_recv().unwrap() else { panic!() };
        assert!(p.expired.load(Ordering::Relaxed));
    }
    #[test]
    fn notify_goes_to_log() {
        let (h, rx, _) = handler_setup(Duration::from_secs(1));
        assert_eq!(h(Request::Notify { text: "Blocked: x".into() }), None);
        assert!(matches!(rx.try_recv().unwrap(), GuiMsg::Notify(t) if t == "Blocked: x"));
    }
    fn pending() -> (PendingApproval, Receiver<Decision>) {
        let (reply, rx) = mpsc::channel();
        let p = PendingApproval {
            tool_name: "Bash".into(),
            summary: "rm a".into(),
            matched_rule: "r".into(),
            purpose: String::new(),
            received_at: Instant::now(),
            reply,
            expired: Arc::new(AtomicBool::new(false)),
        };
        (p, rx)
    }
    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn allow_click_delay() {
        let t = Instant::now();
        assert!(!allow_click_accepted(t, t + MS(400), false));
        assert!(allow_click_accepted(t, t + MS(600), false));
        assert!(!allow_click_accepted(t, t + MS(600), true));
    }
    #[test]
    fn stale_decision_not_applied_to_new_front() {
        let t = Instant::now();
        let mut q = ApprovalQueue::default();
        let (a, a_rx) = pending();
        let (b, b_rx) = pending();
        q.push(a, t);
        q.push(b, t);
        let a_seq = q.front_seq().unwrap();
        assert!(q.answer(a_seq, Decision::Deny, t + MS(600), false).is_some());
        assert_eq!(a_rx.try_recv(), Ok(Decision::Deny));
        // Second click of a double-click, still bound to A, must not touch B.
        assert!(q.answer(a_seq, Decision::Allow, t + MS(2000), false).is_none());
        assert!(b_rx.try_recv().is_err());
        assert_eq!(q.len(), 1);
    }
    #[test]
    fn allow_ignored_right_after_item_becomes_front() {
        let t = Instant::now();
        let mut q = ApprovalQueue::default();
        let (a, _a_rx) = pending();
        let (b, b_rx) = pending();
        let a_expired = a.expired.clone();
        q.push(a, t);
        q.push(b, t);
        assert!(q.focus_deny);
        // A expires at t+1s; B becomes the front and a click lands right away.
        a_expired.store(true, Ordering::SeqCst);
        q.focus_deny = false;
        q.prune_expired(t + MS(1000));
        assert!(q.focus_deny, "new front focuses [Block]");
        let b_seq = q.front_seq().unwrap();
        assert!(q.answer(b_seq, Decision::Allow, t + MS(1100), false).is_none());
        assert!(b_rx.try_recv().is_err());
        assert!(q.answer(b_seq, Decision::Allow, t + MS(1600), false).is_some());
        assert_eq!(b_rx.try_recv(), Ok(Decision::Allow));
    }
    #[test]
    fn synthetic_allow_ignored_but_deny_accepted() {
        let t = Instant::now();
        let mut q = ApprovalQueue::default();
        let (a, a_rx) = pending();
        q.push(a, t);
        let s = q.front_seq().unwrap();
        assert!(q.answer(s, Decision::Allow, t + MS(5000), true).is_none());
        assert!(a_rx.try_recv().is_err());
        assert!(q.answer(s, Decision::Deny, t + MS(5000), true).is_some());
        assert_eq!(a_rx.try_recv(), Ok(Decision::Deny));
    }
    #[test]
    fn allow_activation_needs_real_pointer_or_key() {
        // (pointer click, focused Enter/Space, AccessKit click request)
        assert!(allow_activation_from_input(true, false, false));
        assert!(allow_activation_from_input(false, true, false));
        // UI Automation Invoke → AccessKit Action::Click, no input event at all.
        assert!(!allow_activation_from_input(false, false, true));
        // An AccessKit request in the same frame taints any activation.
        assert!(!allow_activation_from_input(true, false, true));
        assert!(!allow_activation_from_input(false, true, true));
        assert!(!allow_activation_from_input(false, false, false));
    }
    #[test]
    fn deny_is_always_accepted_for_front() {
        let t = Instant::now();
        let mut q = ApprovalQueue::default();
        let (a, a_rx) = pending();
        q.push(a, t);
        let s = q.front_seq().unwrap();
        assert!(q.answer(s, Decision::Deny, t, false).is_some());
        assert_eq!(a_rx.try_recv(), Ok(Decision::Deny));
        assert!(q.is_empty());
    }
}
