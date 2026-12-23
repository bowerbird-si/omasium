//! Tasks. The UI thread runs foreground tasks from Rune's `poll`; background ones get a small pool.
use std::collections::{BinaryHeap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_task::Runnable;
use futures::channel::oneshot;

const WORKERS: usize = 4;

pub struct Task<T>(TaskState<T>);
enum TaskState<T> {
    Ready(Option<T>),
    Spawned(async_task::Task<T>),
}
impl<T> Task<T> {
    pub fn ready(value: T) -> Self {
        Self(TaskState::Ready(Some(value)))
    }
    pub fn detach(self) {
        if let TaskState::Spawned(task) = self.0 {
            task.detach();
        }
    }
    pub fn is_ready(&self) -> bool {
        match &self.0 {
            TaskState::Ready(_) => true,
            TaskState::Spawned(task) => task.is_finished(),
        }
    }
}
impl<T> Future for Task<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        match &mut self.get_mut().0 {
            TaskState::Ready(value) => {
                Poll::Ready(value.take().expect("task polled after it finished"))
            }
            TaskState::Spawned(task) => Pin::new(task).poll(cx),
        }
    }
}
impl<T> Unpin for Task<T> {}

#[derive(Default)]
struct Pool {
    queue: Mutex<VecDeque<Runnable>>,
    ready: Condvar,
}
fn pool() -> &'static Pool {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let pool: &'static Pool = Box::leak(Box::default());
        for n in 0..WORKERS {
            std::thread::Builder::new()
                .name(format!("background-{n}"))
                .spawn(move || {
                    loop {
                        let mut queue = pool.queue.lock().unwrap();
                        let runnable = loop {
                            match queue.pop_front() {
                                Some(runnable) => break runnable,
                                None => queue = pool.ready.wait(queue).unwrap(),
                            }
                        };
                        drop(queue);
                        runnable.run();
                    }
                })
                .expect("spawn background thread");
        }
        pool
    })
}

struct Timer {
    due: Instant,
    done: oneshot::Sender<()>,
}
impl PartialEq for Timer {
    fn eq(&self, o: &Self) -> bool {
        self.due == o.due
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Timer {
    // `BinaryHeap` pops the greatest: the earliest deadline.
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.due.cmp(&self.due)
    }
}
type Timers = (Mutex<BinaryHeap<Timer>>, Condvar);
fn timers() -> &'static Timers {
    static TIMERS: OnceLock<&'static Timers> = OnceLock::new();
    TIMERS.get_or_init(|| {
        let timers: &'static Timers = Box::leak(Box::default());
        std::thread::Builder::new()
            .name("timers".into())
            .spawn(move || {
                let mut heap = timers.0.lock().unwrap();
                loop {
                    let now = Instant::now();
                    while heap.peek().is_some_and(|t| t.due <= now) {
                        let _ = heap.pop().unwrap().done.send(());
                    }
                    heap = match heap.peek().map(|t| t.due - now) {
                        Some(wait) => timers.1.wait_timeout(heap, wait).unwrap().0,
                        None => timers.1.wait(heap).unwrap(),
                    };
                }
            })
            .expect("spawn timer thread");
        timers
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BackgroundExecutor;
impl BackgroundExecutor {
    pub fn spawn<R: Send + 'static>(
        &self,
        future: impl Future<Output = R> + Send + 'static,
    ) -> Task<R> {
        let (runnable, task) = async_task::spawn(future, |runnable| {
            let pool = pool();
            pool.queue.lock().unwrap().push_back(runnable);
            pool.ready.notify_one();
        });
        runnable.schedule();
        Task(TaskState::Spawned(task))
    }
    pub fn timer(&self, duration: Duration) -> Task<()> {
        if duration.is_zero() {
            return Task::ready(());
        }
        let (done, wait) = oneshot::channel();
        let timers = timers();
        timers.0.lock().unwrap().push(Timer {
            due: Instant::now() + duration,
            done,
        });
        timers.1.notify_one();
        self.spawn(async move {
            let _ = wait.await;
        })
    }
    pub fn now(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Default)]
pub(crate) struct Foreground {
    queue: Mutex<VecDeque<Runnable>>,
    waker: Mutex<Option<rune::Waker>>,
}
impl Foreground {
    pub fn set_waker(&self, waker: rune::Waker) {
        waker();
        *self.waker.lock().unwrap() = Some(waker);
    }
    pub fn wake(&self) {
        let waker = self.waker.lock().unwrap().clone();
        if let Some(waker) = waker {
            waker();
        }
    }
    /// Runs what was ready when it was called, so tasks that reschedule themselves can't starve
    /// input. Returns whether any ran.
    pub fn run_ready(&self) -> bool {
        let count = self.queue.lock().unwrap().len();
        for _ in 0..count {
            let Some(runnable) = self.queue.lock().unwrap().pop_front() else {
                break;
            };
            runnable.run();
        }
        count > 0
    }
}

#[derive(Clone)]
pub struct ForegroundExecutor(pub(crate) Arc<Foreground>);
impl ForegroundExecutor {
    pub fn spawn<R: 'static>(&self, future: impl Future<Output = R> + 'static) -> Task<R> {
        let foreground = Arc::downgrade(&self.0);
        let (runnable, task) = async_task::spawn_local(future, move |runnable| {
            if let Some(foreground) = foreground.upgrade() {
                foreground.queue.lock().unwrap().push_back(runnable);
                foreground.wake();
            } else {
                // The app is gone. Dropping the runnable here would drop the future on whichever
                // thread woke it.
                std::mem::forget(runnable);
            }
        });
        runnable.schedule();
        Task(TaskState::Spawned(task))
    }
}
