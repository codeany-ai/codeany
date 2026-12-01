//! The small runtime CodeAny's engine runs on, with or without a window.
//!
//! The engine ([`crate::hub::Engine`]) is single-threaded state that awaits
//! agl and the network. In the app it runs on the window's thread; in
//! `codeany serve` on a thread of its own. This gives it what it needs from
//! either, in the shape gpui gives a view: [`Model`] (state shared on one
//! thread), [`Cx`] (spawn, notify, emit), [`WeakModel::update`] from a
//! spawned task, and [`Task`] (cancelled when dropped, unless detached).

use std::{
    cell::{Cell, RefCell},
    future::Future,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context as TaskContext, Poll},
    time::Duration,
};

use futures::{
    channel::oneshot,
    future::{AbortHandle, Abortable, LocalBoxFuture},
};

/// Runs a future on the engine's thread.
pub type Spawner = Rc<dyn Fn(LocalBoxFuture<'static, ()>)>;

/// What the engine tells whoever shows it.
pub enum Signal<Ev> {
    /// Something changed: look again.
    Notify,
    Emit(Ev),
}

/// State on the engine's thread.
pub trait Entity: 'static {
    type Event: 'static;
}

struct Runtime<E: Entity> {
    spawner: Spawner,
    sink: Box<dyn Fn(Signal<E::Event>)>,
    /// Called after an update that notified (gpui's `observe_self`).
    after_notify: RefCell<Option<Rc<dyn Fn(&mut E, &mut Cx<E>)>>>,
    notified: Cell<bool>,
}

/// The engine, shared on its thread.
pub struct Model<E: Entity> {
    state: Rc<RefCell<E>>,
    rt: Rc<Runtime<E>>,
}

impl<E: Entity> Clone for Model<E> {
    fn clone(&self) -> Self {
        Self { state: self.state.clone(), rt: self.rt.clone() }
    }
}

/// A handle that does not keep the engine alive.
pub struct WeakModel<E: Entity> {
    state: Weak<RefCell<E>>,
    rt: Rc<Runtime<E>>,
}

impl<E: Entity> Clone for WeakModel<E> {
    fn clone(&self) -> Self {
        Self { state: self.state.clone(), rt: self.rt.clone() }
    }
}

/// The engine went away.
#[derive(Debug)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the engine is gone")
    }
}

impl<E: Entity> Model<E> {
    /// Make the engine: `spawner` runs its tasks, `sink` hears what it says.
    pub fn new(spawner: Spawner, sink: impl Fn(Signal<E::Event>) + 'static, build: impl FnOnce(&mut Cx<E>) -> E) -> Self {
        let rt = Rc::new(Runtime {
            spawner,
            sink: Box::new(sink),
            after_notify: RefCell::new(None),
            notified: Cell::new(false),
        });
        // The engine is built with a context whose handle resolves once it exists.
        let state: Rc<RefCell<E>> = Rc::new_cyclic(|weak: &Weak<RefCell<E>>| {
            let mut cx = Cx { this: WeakModel { state: weak.clone(), rt: rt.clone() } };
            let engine = build(&mut cx);
            RefCell::new(engine)
        });
        let model = Self { state, rt };
        // What was notified while it was being built.
        model.rt.notified.set(false);
        model
    }

    /// Run `hook` after every update that notified.
    pub fn after_notify(&self, hook: impl Fn(&mut E, &mut Cx<E>) + 'static) {
        *self.rt.after_notify.borrow_mut() = Some(Rc::new(hook));
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut E, &mut Cx<E>) -> R) -> R {
        update(&self.state, &self.rt, f)
    }

    pub fn read<R>(&self, f: impl FnOnce(&E) -> R) -> R {
        f(&self.state.borrow())
    }
}

fn update<E: Entity, R>(state: &Rc<RefCell<E>>, rt: &Rc<Runtime<E>>, f: impl FnOnce(&mut E, &mut Cx<E>) -> R) -> R {
    let mut cx = Cx { this: WeakModel { state: Rc::downgrade(state), rt: rt.clone() } };
    let mut engine = state.borrow_mut();
    let out = f(&mut engine, &mut cx);
    if rt.notified.replace(false) {
        let hook = rt.after_notify.borrow().clone();
        if let Some(hook) = hook {
            hook(&mut engine, &mut cx);
            rt.notified.set(false);
        }
    }
    out
}

impl<E: Entity> WeakModel<E> {
    pub fn update<R>(&self, _cx: &mut AsyncCx<E>, f: impl FnOnce(&mut E, &mut Cx<E>) -> R) -> Result<R, Gone> {
        let state = self.state.upgrade().ok_or(Gone)?;
        Ok(update(&state, &self.rt, f))
    }
}

/// What an update of the engine can do besides changing it.
pub struct Cx<E: Entity> {
    this: WeakModel<E>,
}

impl<E: Entity> Cx<E> {
    /// Whoever shows the engine should look again.
    pub fn notify(&mut self) {
        self.this.rt.notified.set(true);
        (self.this.rt.sink)(Signal::Notify);
    }

    pub fn emit(&mut self, event: E::Event) {
        (self.this.rt.sink)(Signal::Emit(event));
    }

    /// Run `f` on the engine's thread; it updates the engine through the
    /// handle it is given.
    pub fn spawn<R: 'static>(&self, f: impl AsyncFnOnce(WeakModel<E>, &mut AsyncCx<E>) -> R + 'static) -> Task<R> {
        let this = self.this.clone();
        let rt = self.this.rt.clone();
        spawn_on(&self.this.rt.spawner, async move {
            let mut cx = AsyncCx { _rt: rt };
            f(this, &mut cx).await
        })
    }
}

/// The context a spawned task updates the engine with.
pub struct AsyncCx<E: Entity> {
    _rt: Rc<Runtime<E>>,
}

fn spawn_on<R: 'static>(spawner: &Spawner, fut: impl Future<Output = R> + 'static) -> Task<R> {
    let (tx, rx) = oneshot::channel();
    let (abort, registration) = AbortHandle::new_pair();
    let fut = Abortable::new(fut, registration);
    spawner(Box::pin(async move {
        if let Ok(out) = fut.await {
            let _ = tx.send(out);
        }
    }));
    Task { inner: TaskInner::Spawned { rx, abort: Some(abort) } }
}

/// A running piece of work: dropping it cancels it, `detach` lets it run on.
#[must_use]
pub struct Task<T> {
    inner: TaskInner<T>,
}

enum TaskInner<T> {
    Ready(Option<T>),
    Spawned { rx: oneshot::Receiver<T>, abort: Option<AbortHandle> },
}

impl<T> Task<T> {
    pub fn ready(value: T) -> Self {
        Self { inner: TaskInner::Ready(Some(value)) }
    }

    pub fn detach(mut self) {
        if let TaskInner::Spawned { abort, .. } = &mut self.inner {
            abort.take();
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        if let TaskInner::Spawned { abort: Some(abort), .. } = &mut self.inner {
            abort.abort();
        }
    }
}

impl<T> Unpin for Task<T> {}

impl<T> Future for Task<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<T> {
        match &mut self.inner {
            TaskInner::Ready(value) => Poll::Ready(value.take().expect("a ready task is awaited once")),
            // Cancelled: whoever awaits it waits for good, as the engine is going.
            TaskInner::Spawned { rx, .. } => match Pin::new(rx).poll(cx) {
                Poll::Ready(Ok(value)) => Poll::Ready(value),
                Poll::Ready(Err(_)) | Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// Wait `duration`, on any executor.
pub async fn sleep(duration: Duration) {
    let (tx, rx) = oneshot::channel::<()>();
    crate::agl_bridge::runtime().spawn(async move {
        tokio::time::sleep(duration).await;
        let _ = tx.send(());
    });
    let _ = rx.await;
}

/// Run blocking `f` on a thread of its own; its result.
pub fn blocking<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> impl Future<Output = R> {
    let (tx, rx) = oneshot::channel();
    crate::agl_bridge::runtime().spawn_blocking(move || {
        let _ = tx.send(f());
    });
    async move {
        match rx.await {
            Ok(value) => value,
            Err(_) => futures::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter {
        n: u32,
        published: u32,
    }

    impl Entity for Counter {
        type Event = u32;
    }

    /// A spawner for tests: a local pool run by hand.
    fn pool() -> (futures::executor::LocalPool, Spawner) {
        use futures::task::LocalSpawnExt as _;
        let pool = futures::executor::LocalPool::new();
        let spawner = pool.spawner();
        (pool, Rc::new(move |fut| spawner.spawn_local(fut).unwrap()))
    }

    #[test]
    fn spawned_work_updates_and_notifies() {
        let (mut pool, spawner) = pool();
        let events = Rc::new(RefCell::new(Vec::new()));
        let seen = events.clone();
        let model = Model::new(
            spawner,
            move |signal| {
                if let Signal::Emit(n) = signal {
                    seen.borrow_mut().push(n);
                }
            },
            |_| Counter { n: 0, published: 0 },
        );
        model.after_notify(|this, _| this.published += 1);
        let task = model.update(|_, cx| {
            cx.spawn(async move |this, cx| {
                this.update(cx, |this, cx| {
                    this.n += 1;
                    cx.emit(this.n);
                    cx.notify();
                })
                .unwrap();
                7
            })
        });
        assert_eq!(pool.run_until(task), 7);
        assert_eq!(model.read(|c| (c.n, c.published)), (1, 1));
        assert_eq!(*events.borrow(), vec![1]);

        // Dropped before it ran: it never does.
        model.update(|_, cx| {
            drop(cx.spawn(async move |this, cx| {
                this.update(cx, |this, _| this.n += 100).unwrap();
            }))
        });
        // Detached: it runs.
        model.update(|_, cx| {
            cx.spawn(async move |this, cx| {
                this.update(cx, |this, _| this.n += 10).unwrap();
            })
            .detach()
        });
        pool.run_until_stalled();
        assert_eq!(model.read(|c| c.n), 11);
    }
}
