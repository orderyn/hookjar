//! The one job that picks what to send: new webhooks, retries and replays.
//!
//! It always asks the database, so after a restart there is nothing to load or
//! to repair. The rules are in docs/system-design/04-delivery.md.

use std::collections::{HashMap, HashSet};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, Semaphore};
use tokio::task::{self, JoinError, JoinSet};
use tokio::time::{Instant, sleep, timeout};

use crate::forwarder::{Forwarder, Reply, Unreachable};
use crate::reader::{Due, Reader, Waiting};
use crate::receiver::MAX_BODIES_IN_MEMORY;
use crate::time::{now_ms, short};
use crate::writer::{Attempt, Next, Writer};

#[derive(Clone, Debug)]
pub struct Settings {
    /// How many webhooks are sent at the same time.
    pub concurrency: usize,
    pub max_attempts: u32,
    /// Before trying a webhook again that the app didn't accept.
    pub retry: Backoff,
    /// Before checking again whether the app can be reached.
    pub probe: Backoff,
    /// How often to look for work that nobody told us about, such as a replay.
    pub poll: Duration,
    /// How long running sends may still take when hookjar stops.
    pub shutdown: Duration,
}

impl Settings {
    pub fn new(concurrency: usize, max_attempts: u32) -> Self {
        Self {
            concurrency,
            max_attempts,
            retry: Backoff {
                first: Duration::from_secs(2),
                max: Duration::from_secs(60 * 60),
            },
            probe: Backoff {
                first: Duration::from_secs(1),
                max: Duration::from_secs(15),
            },
            poll: Duration::from_secs(1),
            shutdown: Duration::from_secs(10),
        }
    }

    /// Slots that important webhooks leave to normal ones, if any are waiting.
    fn kept_for_normal(&self) -> usize {
        match self.concurrency {
            1 => 0,
            slots => (slots / 5).max(1),
        }
    }
}

/// Each wait is twice as long as the one before, up to a limit.
#[derive(Clone, Copy, Debug)]
pub struct Backoff {
    pub first: Duration,
    pub max: Duration,
}

impl Backoff {
    fn after(&self, failures: u32) -> Duration {
        let factor = 2_u32.saturating_pow(failures.saturating_sub(1));
        self.first.saturating_mul(factor).min(self.max)
    }
}

pub struct Dispatcher {
    courier: Arc<Courier>,
    app: App,
    /// Goes up each time the app goes down or comes back.
    epoch: u64,
    /// Whether the database knows about the last change.
    app_saved: bool,
    /// All webhooks that must not be picked now, because they are being sent or
    /// their result isn't saved yet.
    sending: HashMap<task::Id, Sending>,
    tasks: JoinSet<Result<(), Unreachable>>,
    /// Tells that a probe has a connection.
    connected: Arc<Notify>,
}

enum App {
    Up,
    Down {
        since: i64,
        error: String,
        failures: u32,
        next_probe: Instant,
    },
}

struct Sending {
    due: Due,
    /// Only a send from the current epoch says something about the app. An older
    /// one may have had its connection for a long time.
    epoch: u64,
}

/// What each send needs.
struct Courier {
    reader: Reader,
    writer: Writer,
    forwarder: Forwarder,
    settings: Settings,
    memory: Semaphore,
}

impl Dispatcher {
    pub fn new(reader: Reader, writer: Writer, forwarder: Forwarder, settings: Settings) -> Self {
        Self {
            courier: Arc::new(Courier {
                reader,
                writer,
                forwarder,
                settings,
                memory: Semaphore::new(MAX_BODIES_IN_MEMORY),
            }),
            app: App::Up,
            epoch: 0,
            // The last run may have ended while the app was down.
            app_saved: false,
            sending: HashMap::new(),
            tasks: JoinSet::new(),
            connected: Arc::default(),
        }
    }

    /// Runs until `stop` finishes, then lets running sends end.
    pub async fn run(mut self, stop: impl Future<Output = ()>) {
        let mut stop = pin!(stop);
        loop {
            if !self.app_saved {
                self.save_app().await;
            }
            let wait = self.send_waiting().await;
            tokio::select! {
                biased;
                () = &mut stop => break,
                () = self.connected.notified() => self.reachable(),
                Some(result) = self.tasks.join_next_with_id() => self.finished(result),
                () = self.courier.writer.webhook_saved() => {}
                () = sleep(wait) => {}
            }
            // One look at the database is enough for all that finished by now.
            while let Some(result) = self.tasks.try_join_next_with_id() {
                self.finished(result);
            }
        }

        let running = async { while self.tasks.join_next().await.is_some() {} };
        if timeout(self.courier.settings.shutdown, running)
            .await
            .is_err()
        {
            let count = self.tasks.len();
            tracing::warn!("{count} webhook(s) were still being sent. They stay pending");
            self.tasks.shutdown().await;
        }
        // From now on, nobody knows whether the app is down.
        let _ = self.courier.writer.app_is_up().await;
    }

    /// Fills the free slots. Returns after how long to look again, if nothing
    /// happens before that.
    async fn send_waiting(&mut self) -> Duration {
        let settings = &self.courier.settings;
        let poll = settings.poll;
        let free = match self.app {
            App::Up => settings.concurrency.saturating_sub(self.sending.len()),
            App::Down { next_probe, .. } => {
                let wait = next_probe.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    return wait.min(poll);
                }
                // One webhook at a time finds out whether the app is back.
                usize::from(self.sending.values().all(|sent| sent.epoch != self.epoch))
            }
        };
        if free == 0 {
            return poll;
        }

        let now = now_ms();
        let waiting = match self.courier.reader.waiting(now, settings.concurrency).await {
            Ok(waiting) => waiting,
            Err(error) => {
                tracing::error!("can't read which webhooks are waiting: {error:#}");
                sleep(poll).await;
                return Duration::ZERO;
            }
        };
        let until_next = waiting.next_at.map(|at| at.saturating_sub(now));
        for due in self.pick(waiting, free) {
            self.start(due);
        }
        match until_next.map(u64::try_from) {
            Some(Ok(ms)) => Duration::from_millis(ms).min(poll),
            _ => poll,
        }
    }

    /// Important webhooks go first, unless normal ones have fewer slots than are
    /// kept for them.
    fn pick(&self, mut waiting: Waiting, free: usize) -> Vec<Due> {
        let sending: HashSet<i64> = self.sending.values().map(|s| s.due.delivery_id).collect();
        waiting
            .important
            .retain(|due| !sending.contains(&due.delivery_id));
        waiting
            .normal
            .retain(|due| !sending.contains(&due.delivery_id));

        let mut important = waiting.important.into_iter();
        let mut normal = waiting.normal.into_iter();
        let mut normal_slots = self.sending.values().filter(|s| !s.due.important).count();
        let kept = self.courier.settings.kept_for_normal();

        let mut picked = Vec::new();
        while picked.len() < free {
            let next = if normal_slots < kept {
                normal.next().or_else(|| important.next())
            } else {
                important.next().or_else(|| normal.next())
            };
            let Some(due) = next else { break };
            normal_slots += usize::from(!due.important);
            picked.push(due);
        }
        picked
    }

    fn start(&mut self, due: Due) {
        let probe = matches!(self.app, App::Down { .. });
        let connected = self.connected.clone();
        let courier = self.courier.clone();
        let task = self.tasks.spawn({
            let due = due.clone();
            async move {
                let connected = || {
                    if probe {
                        connected.notify_one();
                    }
                };
                courier.deliver(&due, connected).await
            }
        });
        let epoch = self.epoch;
        self.sending.insert(task.id(), Sending { due, epoch });
    }

    fn finished(&mut self, result: Result<(task::Id, Result<(), Unreachable>), JoinError>) {
        let id = result.as_ref().map_or_else(JoinError::id, |(id, _)| *id);
        let Some(sent) = self.sending.remove(&id) else {
            return;
        };
        match result {
            Ok((_, Ok(()))) => {}
            // The webhook itself stays as it was: still waiting, without a try used.
            Ok((_, Err(Unreachable(error)))) => {
                if sent.epoch == self.epoch {
                    self.unreachable(error);
                }
            }
            // A bug in hookjar. It counts as a try, because otherwise the same
            // webhook could cause it again and again.
            Err(error) => {
                tracing::error!("sending #{} crashed: {error}", sent.due.event_id);
                let courier = self.courier.clone();
                let due = sent.due.clone();
                let task = self.tasks.spawn(async move {
                    let error = "hookjar crashed while sending it".to_owned();
                    let reply = Reply::error(now_ms(), Duration::ZERO, error);
                    courier.record(&due, reply).await;
                    Ok(())
                });
                self.sending.insert(task.id(), sent);
            }
        }
    }

    fn reachable(&mut self) {
        if let App::Down { since, .. } = self.app {
            let origin = self.courier.forwarder.target().origin();
            tracing::info!("{origin} is back after {}", short(now_ms() - since));
            self.app = App::Up;
            self.epoch += 1;
            self.app_saved = false;
        }
    }

    fn unreachable(&mut self, error: String) {
        let probe = self.courier.settings.probe;
        match &mut self.app {
            App::Up => {
                let origin = self.courier.forwarder.target().origin();
                tracing::warn!("can't reach {origin}: {error}. Webhooks wait until it is back");
                self.app = App::Down {
                    since: now_ms(),
                    error,
                    failures: 1,
                    next_probe: Instant::now() + probe.after(1),
                };
                self.epoch += 1;
                self.app_saved = false;
            }
            App::Down {
                error: last,
                failures,
                next_probe,
                ..
            } => {
                *failures += 1;
                *next_probe = Instant::now() + probe.after(*failures);
                if *last != error {
                    *last = error;
                    self.app_saved = false;
                }
            }
        }
    }

    /// Lets `hookjar list` say that the app is down.
    async fn save_app(&mut self) {
        let writer = &self.courier.writer;
        let saved = match &self.app {
            App::Up => writer.app_is_up().await,
            App::Down { since, error, .. } => {
                let origin = self.courier.forwarder.target().origin();
                writer.app_is_down(origin, *since, error.clone()).await
            }
        };
        self.app_saved = saved.is_ok();
    }
}

impl Courier {
    /// Sends one webhook and saves how that went.
    async fn deliver(&self, due: &Due, connected: impl FnOnce()) -> Result<(), Unreachable> {
        let reply = {
            let size = due.body_size.min(MAX_BODIES_IN_MEMORY as u32);
            let _memory = self.memory.acquire_many(size).await;
            match self.reader.event(due.event_id).await {
                Ok(event) => {
                    let number = due.tries + 1;
                    self.forwarder
                        .send(event, due.event_id, number, connected)
                        .await?
                }
                Err(error) => {
                    let error = format!("can't be read: {error:#}");
                    Reply::error(now_ms(), Duration::ZERO, error)
                }
            }
        };
        self.record(due, reply).await;
        Ok(())
    }

    async fn record(&self, due: &Due, reply: Reply) {
        let id = due.event_id;
        let outcome = reply.outcome;
        let tries = due.tries + 1;
        let max = self.settings.max_attempts;

        let next = if outcome.is_success() {
            tracing::info!("delivered #{id}: {outcome}");
            Next::Delivered
        } else if tries >= max {
            tracing::error!("gave up on #{id} after {tries} tries: {outcome}");
            Next::Failed
        } else {
            let wait = vary(self.settings.retry.after(tries)).as_millis() as i64;
            let about = short(wait + 500);
            tracing::warn!("try {tries} of {max} for #{id}: {outcome}. Trying again in {about}");
            Next::RetryAt(now_ms() + wait)
        };

        let attempt = Attempt {
            delivery_id: due.delivery_id,
            started_at: reply.started_at,
            outcome,
            reply: reply.start,
            next,
        };
        // Never gives up, for example while the disk is full. Without a saved
        // result, the app would get the same webhook over and over.
        while self.writer.record(attempt.clone()).await.is_err() {
            sleep(self.settings.poll).await;
        }
    }
}

/// Changes a wait by up to 20%, so that webhooks that failed together don't all
/// come back together.
fn vary(wait: Duration) -> Duration {
    wait.mul_f64(0.8 + 0.4 * fastrand::f64())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use bytes::Bytes;
    use http_body_util::Empty;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use rusqlite::Connection;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::db;
    use crate::writer::NewEvent;

    const MS: Duration = Duration::from_millis(1);

    /// Short waits, but no regular look at the database. So if hookjar misses that
    /// there is something to do, a test hangs instead of being a little slower.
    fn settings() -> Settings {
        Settings {
            concurrency: 10,
            max_attempts: 20,
            retry: Backoff {
                first: 20 * MS,
                max: 80 * MS,
            },
            probe: Backoff {
                first: 20 * MS,
                max: 80 * MS,
            },
            poll: Duration::from_secs(60),
            shutdown: 200 * MS,
        }
    }

    /// An app that replies the way a test wants it to.
    struct TestApp {
        address: String,
        /// The event and the attempt of each request.
        seen: Arc<Mutex<Vec<(i64, u32)>>>,
    }

    impl TestApp {
        /// `reply` returns a status, or `None` to drop the connection.
        async fn start<R>(
            address: &str,
            reply: impl Fn(i64, u32) -> R + Clone + Send + 'static,
        ) -> Self
        where
            R: Future<Output = Option<u16>> + Send + 'static,
        {
            let listener = TcpListener::bind(address).await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let seen = Arc::new(Mutex::new(Vec::new()));
            tokio::spawn({
                let seen = seen.clone();
                async move {
                    loop {
                        let (stream, _) = listener.accept().await.unwrap();
                        let (seen, reply) = (seen.clone(), reply.clone());
                        let service = service_fn(move |request: Request<Incoming>| {
                            let number = |name| {
                                let value = request.headers()[name].to_str().unwrap();
                                value.parse::<i64>().unwrap()
                            };
                            let id = number("hookjar-event-id");
                            let attempt = number("hookjar-attempt") as u32;
                            seen.lock().unwrap().push((id, attempt));
                            let status = reply(id, attempt);
                            async move {
                                let mut response = Response::new(Empty::<Bytes>::new());
                                *response.status_mut() =
                                    status.await.ok_or("dropped")?.try_into().unwrap();
                                Ok::<_, &str>(response)
                            }
                        });
                        tokio::spawn(
                            hyper::server::conn::http1::Builder::new()
                                .serve_connection(TokioIo::new(stream), service),
                        );
                    }
                }
            });
            Self { address, seen }
        }

        async fn always(status: u16) -> Self {
            Self::start("127.0.0.1:0", move |_, _| async move { Some(status) }).await
        }

        fn seen(&self) -> Vec<(i64, u32)> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// The sending half of hookjar with its own database.
    struct Jar {
        dir: tempfile::TempDir,
        writer: Writer,
        db: Connection,
        /// How long the app has to reply.
        timeout: Duration,
        stop: Option<oneshot::Sender<()>>,
        running: Option<JoinHandle<()>>,
    }

    impl Jar {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("hookjar.db");
            let (writer, _thread) = Writer::start(db::open(&path).unwrap());
            Self {
                db: Connection::open(&path).unwrap(),
                dir,
                writer,
                timeout: Duration::from_secs(60),
                stop: None,
                running: None,
            }
        }

        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("hookjar.db")
        }

        fn dispatcher(&self, app: &str, settings: Settings) -> Dispatcher {
            let target = format!("http://{app}").parse().unwrap();
            let forwarder = Forwarder::new(target, "me", 300 * MS, self.timeout).unwrap();
            let reader = Reader::new(db::open_to_read(&self.path()).unwrap());
            Dispatcher::new(reader, self.writer.clone(), forwarder, settings)
        }

        fn start(&mut self, app: &str, settings: Settings) {
            let (stop, stopped) = oneshot::channel();
            let dispatcher = self.dispatcher(app, settings);
            self.stop = Some(stop);
            self.running = Some(tokio::spawn(dispatcher.run(async {
                let _ = stopped.await;
            })));
        }

        async fn stop(&mut self) {
            let _ = self.stop.take().unwrap().send(());
            self.running.take().unwrap().await.unwrap();
        }

        async fn receive(&self, important: bool) -> i64 {
            let event = NewEvent {
                received_at: now_ms(),
                important,
                method: "POST".into(),
                path: "/".into(),
                headers: Vec::new(),
                body: b"{}".to_vec(),
                _memory: None,
            };
            self.writer.save(event).await.unwrap()
        }

        /// State and tries of each webhook, such as "delivered 1, pending 0".
        fn states(&self) -> String {
            let sql = "SELECT coalesce(group_concat(state || ' ' || attempts, ', '), '')
                       FROM (SELECT * FROM deliveries ORDER BY id)";
            self.db.query_row(sql, [], |row| row.get(0)).unwrap()
        }

        fn results(&self) -> String {
            let sql = "SELECT coalesce(group_concat(coalesce(status_code, error), ', '), '')
                       FROM (SELECT * FROM attempts ORDER BY id)";
            self.db.query_row(sql, [], |row| row.get(0)).unwrap()
        }

        /// Why the app is down, or nothing.
        fn down(&self) -> String {
            let sql = "SELECT coalesce(max(last_error), '') FROM targets";
            self.db.query_row(sql, [], |row| row.get(0)).unwrap()
        }

        async fn wait_for(&self, expected: &str) {
            let states = || self.states();
            wait_until(states, |states| states == expected).await;
        }
    }

    async fn wait_until<T: std::fmt::Debug>(get: impl Fn() -> T, done: impl Fn(&T) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(&get()) {
            assert!(Instant::now() < end, "still {:?}", get());
            sleep(2 * MS).await;
        }
    }

    /// An address where nothing listens yet. Picking any free port could give one that
    /// another test gets in the meantime. The system never gives out these low ones.
    fn free_address() -> String {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            let n = std::process::id() * 10 + NEXT.fetch_add(1, Ordering::Relaxed);
            let address = format!("127.0.0.1:{}", 25_000 + n % 5_000);
            if std::net::TcpListener::bind(&address).is_ok() {
                return address;
            }
        }
    }

    fn all(count: usize, state: &str) -> String {
        vec![state; count].join(", ")
    }

    #[tokio::test]
    async fn new_webhooks_go_out_at_once() {
        let app = TestApp::always(204).await;
        let mut jar = Jar::new();
        jar.receive(false).await;
        jar.start(&app.address, settings());

        jar.wait_for("delivered 1").await;
        for sent in 2..5 {
            jar.receive(false).await;
            jar.wait_for(&all(sent, "delivered 1")).await;
        }
        assert_eq!(app.seen(), [(1, 1), (2, 1), (3, 1), (4, 1)]);
        assert_eq!(jar.results(), "204, 204, 204, 204");
    }

    #[tokio::test]
    async fn every_bad_answer_uses_a_try_until_one_is_good() {
        let app = TestApp::start("127.0.0.1:0", |_, attempt| async move {
            match attempt {
                1 => Some(500),
                2 => Some(404),
                3 => Some(302),
                4 => None,
                5 => {
                    sleep(600 * MS).await;
                    Some(200)
                }
                _ => Some(200),
            }
        })
        .await;
        let mut jar = Jar::new();
        jar.timeout = 300 * MS;
        jar.start(&app.address, settings());
        jar.receive(false).await;

        jar.wait_for("delivered 6").await;
        let results = jar.results();
        let results: Vec<&str> = results.split(", ").collect();
        assert_eq!(results[..3], ["500", "404", "302"]);
        assert!(results[3].starts_with("no reply: "), "{results:?}");
        assert_eq!(results[4..], ["no reply within 0.3s", "200"]);
        assert_eq!(app.seen(), (1..=6).map(|n| (1, n)).collect::<Vec<_>>());
        // It was connected each time, so it was never down.
        assert_eq!(jar.down(), "");
    }

    #[tokio::test]
    async fn the_last_try_is_final_and_others_are_not_affected() {
        let app = TestApp::start("127.0.0.1:0", |id, _| async move {
            Some(if id == 1 { 500 } else { 200 })
        })
        .await;
        let mut jar = Jar::new();
        let settings = Settings {
            max_attempts: 3,
            concurrency: 1,
            ..settings()
        };
        jar.start(&app.address, settings);
        for _ in 0..4 {
            jar.receive(false).await;
        }

        jar.wait_for("failed 3, delivered 1, delivered 1, delivered 1")
            .await;
        sleep(200 * MS).await;
        assert_eq!(app.seen().len(), 6);
    }

    #[tokio::test]
    async fn while_the_app_is_down_webhooks_wait_without_using_a_try() {
        let address = free_address();
        let mut jar = Jar::new();
        jar.start(&address, settings());
        for _ in 0..30 {
            jar.receive(false).await;
        }
        wait_until(|| jar.down(), |error| !error.is_empty()).await;
        // Enough time for several probes.
        sleep(400 * MS).await;
        assert_eq!(jar.states(), all(30, "pending 0"));

        let app = TestApp::start(&address, |_, _| async { Some(200) }).await;
        jar.wait_for(&all(30, "delivered 1")).await;
        wait_until(|| jar.down(), String::is_empty).await;
        let mut seen = app.seen();
        seen.sort();
        assert_eq!(seen, (1..=30).map(|id| (id, 1)).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn one_webhook_at_a_time_checks_whether_the_app_is_back() {
        let address = free_address();
        let jar = Jar::new();
        for _ in 0..5 {
            jar.receive(false).await;
        }
        let settings = Settings {
            probe: Backoff {
                first: 200 * MS,
                max: 300 * MS,
            },
            ..settings()
        };
        let mut dispatcher = jar.dispatcher(&address, settings);

        // Up: all of them are tried.
        dispatcher.send_waiting().await;
        assert_eq!(dispatcher.sending.len(), 5);
        let result = dispatcher.tasks.join_next_with_id().await.unwrap();
        dispatcher.finished(result);
        assert!(matches!(dispatcher.app, App::Down { failures: 1, .. }));
        // The other four started before that, so they don't count again.
        while let Some(result) = dispatcher.tasks.join_next_with_id().await {
            dispatcher.finished(result);
        }
        assert!(matches!(dispatcher.app, App::Down { failures: 1, .. }));

        for failures in 2..5 {
            // Too early.
            let wait = dispatcher.send_waiting().await;
            assert_eq!(dispatcher.sending.len(), 0);
            assert!(wait <= 300 * MS, "{wait:?}");
            sleep(wait).await;

            for _ in 0..2 {
                dispatcher.send_waiting().await;
                assert_eq!(dispatcher.sending.len(), 1);
            }
            let result = dispatcher.tasks.join_next_with_id().await.unwrap();
            dispatcher.finished(result);
            assert!(matches!(dispatcher.app, App::Down { failures: n, .. } if n == failures));
        }
    }

    #[tokio::test]
    async fn a_late_reply_does_not_mean_that_the_app_is_back() {
        let app = TestApp::start("127.0.0.1:0", |_, _| async {
            sleep(200 * MS).await;
            Some(200)
        })
        .await;
        let mut jar = Jar::new();
        let never = Duration::from_secs(60);
        let settings = Settings {
            probe: Backoff {
                first: never,
                max: never,
            },
            ..settings()
        };
        // The first one is on its way to the app, and the second can't get there.
        jar.receive(false).await;
        let mut dispatcher = jar.dispatcher(&app.address, settings);
        dispatcher.send_waiting().await;
        wait_until(|| app.seen(), |seen| seen.len() == 1).await;
        dispatcher.unreachable("test".into());
        jar.receive(false).await;

        let (_stop, stopped) = oneshot::channel::<()>();
        jar.running = Some(tokio::spawn(dispatcher.run(async {
            let _ = stopped.await;
        })));
        jar.wait_for("delivered 1, pending 0").await;
        sleep(50 * MS).await;
        assert_eq!(jar.down(), "test");
        assert_eq!(app.seen(), [(1, 1)]);
    }

    #[tokio::test]
    async fn all_slots_are_used_and_never_more() {
        let running = Arc::new(Mutex::new((0, 0)));
        let app = TestApp::start("127.0.0.1:0", {
            let running = running.clone();
            move |_, _| {
                let running = running.clone();
                async move {
                    {
                        let mut running = running.lock().unwrap();
                        running.0 += 1;
                        running.1 = running.1.max(running.0);
                    }
                    sleep(5 * MS).await;
                    running.lock().unwrap().0 -= 1;
                    Some(200)
                }
            }
        })
        .await;
        let mut jar = Jar::new();
        for n in 0..100 {
            jar.receive(n % 3 == 0).await;
        }
        let settings = Settings {
            concurrency: 4,
            ..settings()
        };
        jar.start(&app.address, settings);

        jar.wait_for(&all(100, "delivered 1")).await;
        assert_eq!(running.lock().unwrap().1, 4);
        let mut seen = app.seen();
        seen.sort();
        // Nothing was sent twice.
        assert_eq!(seen, (1..=100).map(|id| (id, 1)).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_slow_webhook_holds_up_only_its_own_slot() {
        let others_are_done = Arc::new(Notify::new());
        let app = TestApp::start("127.0.0.1:0", {
            let others_are_done = others_are_done.clone();
            move |id, _| {
                let others_are_done = others_are_done.clone();
                async move {
                    if id == 1 {
                        others_are_done.notified().await;
                    }
                    Some(200)
                }
            }
        })
        .await;
        let mut jar = Jar::new();
        let settings = Settings {
            concurrency: 2,
            ..settings()
        };
        jar.start(&app.address, settings);
        for _ in 0..20 {
            jar.receive(false).await;
        }
        let others = all(19, "delivered 1");
        jar.wait_for(&format!("pending 0, {others}")).await;
        others_are_done.notify_one();
        jar.wait_for(&format!("delivered 1, {others}")).await;
    }

    #[tokio::test]
    async fn important_webhooks_overtake_the_others() {
        let app = TestApp::start("127.0.0.1:0", |_, _| async {
            sleep(5 * MS).await;
            Some(200)
        })
        .await;
        let mut jar = Jar::new();
        for important in [false, false, true, false, true] {
            jar.receive(important).await;
        }
        let settings = Settings {
            concurrency: 1,
            ..settings()
        };
        jar.start(&app.address, settings);

        jar.wait_for(&all(5, "delivered 1")).await;
        assert_eq!(app.seen(), [(3, 1), (5, 1), (1, 1), (2, 1), (4, 1)]);
    }

    #[tokio::test]
    async fn some_slots_are_kept_for_normal_webhooks() {
        let due = |id, important| Due {
            delivery_id: id,
            event_id: id,
            important,
            tries: 0,
            body_size: 0,
        };
        let jar = Jar::new();
        // Slots, how many wait (important, normal), who gets a slot.
        for (slots, important, normal, expected) in [
            (10, 50, 50, (8, 2)),
            (10, 50, 0, (10, 0)),
            (10, 0, 50, (0, 10)),
            (10, 50, 1, (9, 1)),
            (10, 3, 50, (3, 7)),
            (100, 500, 500, (80, 20)),
            (14, 50, 50, (12, 2)),
            (2, 50, 50, (1, 1)),
            (1, 50, 50, (1, 0)),
            (1, 0, 50, (0, 1)),
        ] {
            let settings = Settings {
                concurrency: slots,
                ..settings()
            };
            let mut dispatcher = jar.dispatcher("127.0.0.1:1", settings);
            // Fill the slots all together, or one after the other.
            for step in [slots, 1] {
                dispatcher.sending.clear();
                while dispatcher.sending.len() < slots {
                    let waiting = Waiting {
                        important: (0..important).map(|id| due(id, true)).collect(),
                        normal: (100_000..100_000 + normal)
                            .map(|id| due(id, false))
                            .collect(),
                        next_at: None,
                    };
                    for due in dispatcher.pick(waiting, step) {
                        let task = tokio::spawn(async {});
                        let sent = Sending { due, epoch: 0 };
                        dispatcher.sending.insert(task.id(), sent);
                    }
                }
                let sending = dispatcher.sending.values();
                let count = sending.clone().filter(|sent| sent.due.important).count();
                assert_eq!((count, slots - count), expected, "{slots} slots");
                let ids: HashSet<i64> = sending.map(|sent| sent.due.delivery_id).collect();
                assert_eq!(ids.len(), slots, "one was picked twice");
            }
        }
    }

    #[tokio::test]
    async fn a_result_that_cannot_be_saved_does_not_send_it_again() {
        let app = TestApp::always(200).await;
        let mut jar = Jar::new();
        jar.db
            .execute_batch(
                "CREATE TRIGGER full BEFORE INSERT ON attempts
                 BEGIN SELECT RAISE(ABORT, 'no space'); END;",
            )
            .unwrap();
        let settings = Settings {
            concurrency: 2,
            poll: 20 * MS,
            ..settings()
        };
        jar.start(&app.address, settings);
        for _ in 0..5 {
            jar.receive(false).await;
        }
        wait_until(|| app.seen().len(), |&seen| seen == 2).await;
        sleep(200 * MS).await;
        // Only the two that have a slot, and only once.
        assert_eq!(app.seen().len(), 2);
        assert_eq!(jar.states(), all(5, "pending 0"));

        jar.db.execute_batch("DROP TRIGGER full").unwrap();
        jar.wait_for(&all(5, "delivered 1")).await;
        assert_eq!(app.seen().len(), 5);
    }

    #[tokio::test]
    async fn stopping_waits_for_running_sends_but_not_forever() {
        let hangs = Arc::new(AtomicBool::new(true));
        let app = TestApp::start("127.0.0.1:0", {
            let hangs = hangs.clone();
            move |id, _| {
                let forever = id == 2 && hangs.load(Ordering::Relaxed);
                async move {
                    sleep(if forever { 60_000 * MS } else { 100 * MS }).await;
                    Some(200)
                }
            }
        })
        .await;
        let mut jar = Jar::new();
        let settings = Settings {
            concurrency: 2,
            shutdown: 1000 * MS,
            ..settings()
        };
        for _ in 0..3 {
            jar.receive(false).await;
        }
        jar.start(&app.address, settings.clone());
        wait_until(|| app.seen().len(), |&seen| seen == 2).await;

        let started = Instant::now();
        jar.stop().await;
        assert!(started.elapsed() < 5000 * MS, "{:?}", started.elapsed());
        assert_eq!(jar.states(), "delivered 1, pending 0, pending 0");
        // The third one never started.
        assert_eq!(app.seen().len(), 2);

        // The next run continues with what was left.
        hangs.store(false, Ordering::Relaxed);
        jar.start(&app.address, settings);
        jar.wait_for(&all(3, "delivered 1")).await;
    }

    #[tokio::test]
    async fn a_clean_stop_forgets_that_the_app_was_down() {
        let address = free_address();
        let mut jar = Jar::new();
        for _ in 0..2 {
            jar.start(&address, settings());
            jar.receive(false).await;
            wait_until(|| jar.down(), |error| !error.is_empty()).await;
            jar.stop().await;
            assert_eq!(jar.down(), "");
        }
        // After a crash it is still there, but the next start clears it.
        jar.writer
            .app_is_down("x".into(), 1, "old".into())
            .await
            .unwrap();
        let app = TestApp::start(&address, |_, _| async { Some(200) }).await;
        jar.start(&app.address, settings());
        wait_until(|| jar.down(), String::is_empty).await;
    }

    fn add_delivery(path: &Path, event_id: i64) {
        Connection::open(path)
            .unwrap()
            .execute(
                "INSERT INTO deliveries (event_id, kind, next_attempt_at) VALUES (?, 'replay', 0)",
                [event_id],
            )
            .unwrap();
    }

    #[tokio::test]
    async fn work_from_another_process_is_found() {
        let app = TestApp::always(200).await;
        let mut jar = Jar::new();
        let settings = Settings {
            poll: 50 * MS,
            ..settings()
        };
        jar.start(&app.address, settings);
        jar.receive(false).await;
        jar.wait_for("delivered 1").await;

        add_delivery(&jar.path(), 1);
        jar.wait_for("delivered 1, delivered 1").await;
        assert_eq!(app.seen(), [(1, 1), (1, 1)]);
    }

    #[tokio::test]
    async fn a_database_that_cannot_be_read_for_a_while_is_survived() {
        let app = TestApp::always(200).await;
        let mut jar = Jar::new();
        jar.receive(false).await;
        jar.db
            .execute_batch("ALTER TABLE deliveries RENAME TO gone")
            .unwrap();
        let settings = Settings {
            poll: 20 * MS,
            ..settings()
        };
        jar.start(&app.address, settings);
        sleep(100 * MS).await;
        assert!(app.seen().is_empty());

        jar.db
            .execute_batch("ALTER TABLE gone RENAME TO deliveries")
            .unwrap();
        jar.wait_for("delivered 1").await;
    }

    #[tokio::test]
    async fn a_damaged_webhook_fails_without_stopping_the_probes() {
        let address = free_address();
        let mut jar = Jar::new();
        let settings = Settings {
            max_attempts: 3,
            ..settings()
        };
        jar.start(&address, settings);
        jar.receive(false).await;
        wait_until(|| jar.down(), |error| !error.is_empty()).await;

        // It has been due the longest, so it is the next probe. But it can't be
        // read, so it says nothing about the app.
        jar.db
            .execute_batch(
                "INSERT INTO events VALUES (2, 0, 'POST', CAST(x'ff' AS TEXT), x'', x'');
                 INSERT INTO deliveries (event_id, kind, next_attempt_at) VALUES (2, 'auto', 0)",
            )
            .unwrap();
        wait_until(
            || jar.states(),
            |states| states.starts_with("pending 0, ") && !states.ends_with("pending 0"),
        )
        .await;

        let _app = TestApp::start(&address, |_, _| async { Some(200) }).await;
        jar.wait_for("delivered 1, failed 3").await;
        let results = jar.results();
        assert!(results.contains("can't be read: "), "{results}");
    }

    #[tokio::test]
    async fn a_crash_while_sending_counts_as_a_try() {
        let app = TestApp::always(200).await;
        let mut jar = Jar::new();
        jar.receive(false).await;
        let mut dispatcher = jar.dispatcher(&app.address, settings());
        let due = dispatcher
            .courier
            .reader
            .waiting(now_ms(), 1)
            .await
            .unwrap();
        let due = due.normal[0].clone();
        let task = dispatcher.tasks.spawn(async { panic!("only a test") });
        dispatcher
            .sending
            .insert(task.id(), Sending { due, epoch: 0 });

        jar.running = Some(tokio::spawn(dispatcher.run(std::future::pending())));
        jar.wait_for("delivered 2").await;
        assert_eq!(jar.results(), "hookjar crashed while sending it, 200");
        assert_eq!(app.seen(), [(1, 2)]);
    }

    #[test]
    fn waits_vary_by_up_to_20_percent() {
        let waits: Vec<f64> = (0..10_000)
            .map(|_| vary(Duration::from_secs(1)).as_secs_f64())
            .collect();
        let shortest = waits.iter().copied().fold(f64::MAX, f64::min);
        let longest = waits.iter().copied().fold(f64::MIN, f64::max);
        assert!((0.8..0.81).contains(&shortest), "{shortest}");
        assert!((1.19..=1.2).contains(&longest), "{longest}");
    }

    #[test]
    fn the_schedule_is_the_one_in_the_design() {
        let settings = Settings::new(10, 20);
        let waits: Vec<u64> = (1..20).map(|n| settings.retry.after(n).as_secs()).collect();
        assert_eq!(
            waits[..11],
            [2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048]
        );
        assert_eq!(waits[11..], [3600; 8]);
        // "About 9 hours"
        assert_eq!(waits.iter().sum::<u64>() / 360, 91);

        let probes: Vec<u64> = (1..8).map(|n| settings.probe.after(n).as_secs()).collect();
        assert_eq!(probes, [1, 2, 4, 8, 15, 15, 15]);
        assert_eq!(settings.probe.after(u32::MAX).as_secs(), 15);
    }
}
