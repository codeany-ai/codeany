//! The engine as the app's windows see it: a gpui entity that runs
//! [`Engine`] on the window thread, passes the windows' requests on, and
//! turns what the engine says into gpui notifications and events.

use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::Rc,
};

use futures::StreamExt as _;
use gpui_kit::*;

use crate::{
    hub::{Engine, HubEvent, Shared},
    rt::{self, Signal},
    tasks::ScheduledTask,
    threads::UserMessage,
};

pub struct Hub {
    engine: rt::Model<Engine>,
    shared: Rc<RefCell<Shared>>,
    /// What the engine said, for the windows.
    said: Rc<RefCell<VecDeque<Signal<HubEvent>>>>,
    _relay: Task<()>,
}

impl EventEmitter<HubEvent> for Hub {}

struct GlobalHub(Entity<Hub>);
impl Global for GlobalHub {}

/// The app's hub, made (and the engine started) on first use.
pub fn hub(cx: &mut App) -> Entity<Hub> {
    if let Some(hub) = cx.try_global::<GlobalHub>() {
        return hub.0.clone();
    }
    let hub = cx.new(Hub::new);
    cx.set_global(GlobalHub(hub.clone()));
    hub
}

impl Hub {
    fn new(cx: &mut Context<Self>) -> Self {
        let foreground = cx.foreground_executor().clone();
        let spawner: rt::Spawner = Rc::new(move |future| foreground.spawn(future).detach());
        let said: Rc<RefCell<VecDeque<Signal<HubEvent>>>> = Rc::default();
        let (wake, mut woken) = futures::channel::mpsc::unbounded::<()>();
        let engine = {
            let said = said.clone();
            crate::hub::start(spawner, move |signal| {
                said.borrow_mut().push_back(signal);
                let _ = wake.unbounded_send(());
            })
        };
        // What the engine says on its own (a reply streams in) reaches the
        // windows on the next turn of the loop.
        let relay = cx.spawn(async move |this, cx| {
            while woken.next().await.is_some() {
                while woken.try_recv().is_ok() {}
                if this.update(cx, |this, cx| this.relay(cx)).is_err() {
                    break;
                }
            }
        });
        let shared = engine.read(Engine::shared);
        Self { engine, shared, said, _relay: relay }
    }

    /// The state the windows read; borrow it briefly, and never across a
    /// call that may change it.
    pub(crate) fn shared(&self) -> Rc<RefCell<Shared>> {
        self.shared.clone()
    }

    fn relay(&mut self, cx: &mut Context<Self>) {
        let said: Vec<Signal<HubEvent>> = self.said.borrow_mut().drain(..).collect();
        let mut notify = false;
        for signal in said {
            match signal {
                Signal::Notify => notify = true,
                Signal::Emit(event) => cx.emit(event),
            }
        }
        if notify {
            cx.notify();
        }
    }

    /// Ask the engine, and pass on at once what it says meanwhile.
    fn ask<R>(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Engine, &mut rt::Cx<Engine>) -> R) -> R {
        let out = self.engine.update(f);
        self.relay(cx);
        out
    }

    pub fn announce(&mut self, event: HubEvent, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.announce(event, ecx));
    }

    pub fn refresh_hosts(&mut self, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.refresh_hosts(ecx));
    }

    pub fn detect_agents(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.detect_agents(machine, ecx));
    }

    pub fn enqueue(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) -> String {
        self.ask(cx, |e, ecx| e.enqueue(id, message, ecx))
    }

    pub fn dispatch_prompt(&mut self, id: u64, steer: bool, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.dispatch_prompt(id, steer, ecx));
    }

    pub fn remove_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.remove_pending_prompt(id, turn_id, ecx));
    }

    pub fn retry_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.retry_pending_prompt(id, turn_id, ecx));
    }

    pub fn stop(&mut self, id: u64, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.stop(id, ecx));
    }

    pub fn answer(&mut self, id: u64, request_id: String, decision: &str, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.answer(id, request_id, decision, ecx));
    }

    pub fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.delete_workspace(id, ecx));
    }

    pub fn remove_thread(&mut self, id: u64, propagate: bool, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.remove_thread(id, propagate, ecx));
    }

    pub fn save_task(&mut self, task: ScheduledTask, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.save_task(task, ecx));
    }

    pub fn delete_task(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.delete_task(id, ecx));
    }

    pub fn set_task_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.set_task_enabled(id, enabled, ecx));
    }

    pub fn run_task_now(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(cx, |e, ecx| e.run_task_now(id, ecx));
    }
}

/// A window and its panel, as [`crate::hub::View::handle`] keeps them.
pub(crate) struct WindowRef {
    pub window: AnyWindowHandle,
    pub panel: WeakEntity<crate::agent_panel::AgentPanel>,
}

impl WindowRef {
    pub fn view(window: AnyWindowHandle, panel: WeakEntity<crate::agent_panel::AgentPanel>, workspace: Option<String>) -> crate::hub::View {
        crate::hub::View::new(Rc::new(WindowRef { window, panel }), workspace)
    }

    pub fn of(view: &crate::hub::View) -> &WindowRef {
        view.handle.downcast_ref::<WindowRef>().expect("a view's handle is its window")
    }
}

/// Forget the panels of windows that closed (an editor window can keep its
/// main window's panel alive).
pub(crate) fn prune(shared: &mut Shared, cx: &App) {
    let alive: Vec<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    shared.prune(|view| alive.contains(&WindowRef::of(view).window.window_id()));
}
