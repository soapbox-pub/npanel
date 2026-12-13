//! The sync worker: subscribe, resync, deploy.
//!
//! Three things drive it:
//!
//! 1. A live subscription to the configured relays for new manifest events.
//! 2. A periodic full re-fetch, so a manifest missed on the wire (relay
//!    downtime, a restart) is still picked up.
//! 3. A blob queue that downloads every file of a new version before that
//!    version is allowed to serve — which it does once the builder has made
//!    each host serving it a build of it.
//!
//! Every step also writes to the `deploy_log` table, which the dashboard shows
//! per version — a failed deploy explains itself without touching the server.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::stream::FuturesUnordered;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, StreamExt};
use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::blobs::BlobStore;
use crate::builds::HostBuilder;
use crate::db::{DeployStatus, Db};
use crate::fields;
use crate::hash::BlobHash;
use crate::log::{with_err, Fields, Logger};
use crate::manifest::{is_site_manifest, manifest_address};
use crate::mime::is_compressible;
use crate::nostr::pool::Filter;
use crate::nostr::service::{blob_url, dedupe, NostrSource};
use crate::nostr::Event;
use crate::nsite_address::{NsiteAddress, SITE_KINDS};
use crate::settings::Settings;
use crate::sites::{
    expand_manifest_files, list_configured_sites, newest_event, prune_deploy_log, record_blob, record_variant_sizes, site_event,
    store_manifest, write_deploy_log,
};

/// Blobs downloaded in parallel within one deploy.
const BLOB_CONCURRENCY: usize = 4;

/// Blobs in a row no server could supply before a deploy stops trying the
/// rest. Deploys take turns, and every attempt at a server that doesn't
/// answer can take the download timeout, so a version whose servers are all
/// dead would otherwise hold up every other site's for hours.
const MAX_FAILURES_IN_A_ROW: usize = 16;

/// Wait before a second attempt at a deploy. It doubles after that.
pub const RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// Sites asked for in one relay query during a resync.
const RESYNC_BATCH: usize = 100;

/// Resync queries in flight at once.
const RESYNC_CONCURRENCY: usize = 4;

/// Authors named by one filter of the live subscription.
const SUBSCRIPTION_AUTHOR_BATCH: usize = 500;

/// Filters in one REQ. Relays cap how many they accept.
const FILTERS_PER_REQ: usize = 10;

/// How long host changes are collected before the subscription is rebuilt.
const HOSTS_CHANGED_DEBOUNCE: Duration = Duration::from_secs(5);

pub struct SyncWorkerDeps {
    pub db: Db,
    pub blobs: BlobStore,
    pub nostr: Arc<dyn NostrSource>,
    pub settings: Arc<Settings>,
    /// Told when a version becomes ready, so the hosts serving it are rebuilt.
    pub builder: HostBuilder,
    pub log: Logger,
    pub retry_backoff: Duration,
}

/// Longest a version whose runs keep failing is left out of the resync.
const MAX_HOLD: Duration = Duration::from_secs(6 * 60 * 60);

/// Why a version is being queued, which decides its place in line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Admission {
    /// A manifest that just arrived, or one somebody asked for by hand.
    /// Someone is waiting to see it, so it goes ahead of everything else.
    Fresh,
    /// Something changed that a failed deploy may have been waiting for: new
    /// fallback servers, a higher limit. Tried at once, whatever its hold,
    /// but behind fresh work.
    Retry,
    /// The resync finding it still not ready. Left alone while a hold earned
    /// by failing lasts.
    Resync,
}

/// A version waiting its turn to deploy.
struct QueuedDeploy {
    event_id: String,
    /// When it may next be attempted, for a retry's backoff.
    after: Instant,
    fresh: bool,
}

/// A version whose last run of attempts was spent, and how long the resync
/// leaves it alone.
struct Hold {
    /// Runs spent in a row.
    runs: u32,
    until: Instant,
}

/// The deploy queue's bookkeeping: what waits, in what order, and what the
/// resync is to leave alone. Owned by the deploy task alone, so taking work
/// and going to sleep can't race a request arriving in between.
///
/// Deploys take turns, and a version that has failed is mostly one whose
/// blobs are gone: its attempts are the slowest work there is, spent on
/// servers that time out. So fresh versions go first, and a version that has
/// spent a run is held back from the resync for one resync interval, then
/// twice that, up to [`MAX_HOLD`]. A site still recovers on its own when its
/// servers come back, just not by retrying every few minutes for months.
#[derive(Default)]
struct DeployQueue {
    entries: Vec<QueuedDeploy>,
    /// Attempts spent on a version in its current run.
    attempts: HashMap<String, u32>,
    holds: HashMap<String, Hold>,
}

impl DeployQueue {
    /// Queue a version with a fresh run of attempts, unless the resync is
    /// asking for one still on hold. Whether it was queued.
    fn admit(&mut self, event_id: String, admission: Admission, now: Instant) -> bool {
        // A version nobody has asked about since well after its hold ran out
        // has been superseded or deleted, and is never coming back.
        self.holds.retain(|_, hold| hold.until + MAX_HOLD > now);
        match admission {
            Admission::Resync if self.holds.get(&event_id).is_some_and(|hold| hold.until > now) => return false,
            Admission::Resync => {}
            Admission::Fresh | Admission::Retry => {
                self.holds.remove(&event_id);
            }
        }

        self.attempts.remove(&event_id);
        let fresh = admission == Admission::Fresh;
        match self.entries.iter_mut().find(|entry| entry.event_id == event_id) {
            // A new reason to deploy overtakes a retry waiting out its backoff.
            Some(pending) => {
                pending.after = pending.after.min(now);
                pending.fresh |= fresh;
            }
            None => self.entries.push(QueuedDeploy { event_id, after: now, fresh }),
        }
        true
    }

    /// The next version due, fresh ones first.
    fn take(&mut self, now: Instant) -> Option<String> {
        let due = |entry: &QueuedDeploy| entry.after <= now;
        let index = self.entries.iter().position(|entry| entry.fresh && due(entry)).or_else(|| self.entries.iter().position(due))?;
        Some(self.entries.remove(index).event_id)
    }

    /// When the soonest version waiting out a backoff falls due.
    fn soonest(&self) -> Option<Instant> {
        self.entries.iter().map(|entry| entry.after).min()
    }

    /// Count a failed attempt. Its number, counting from one.
    fn attempted(&mut self, event_id: &str) -> u32 {
        let attempt = self.attempts.entry(event_id.to_string()).or_default();
        *attempt += 1;
        *attempt
    }

    /// Try a version again at `after`, behind anything fresh.
    fn retry(&mut self, event_id: String, after: Instant) {
        self.entries.push(QueuedDeploy { event_id, after, fresh: false });
    }

    /// A run of attempts is spent: hold the version back from the resync.
    fn spent(&mut self, event_id: &str, interval: Duration, now: Instant) {
        self.attempts.remove(event_id);
        let runs = self.holds.get(event_id).map_or(0, |hold| hold.runs) + 1;
        let wait = interval.saturating_mul(2u32.saturating_pow(runs - 1)).min(MAX_HOLD);
        self.holds.insert(event_id.to_string(), Hold { runs, until: now + wait });
    }

    /// A version is done with, one way or another.
    fn settled(&mut self, event_id: &str) {
        self.attempts.remove(event_id);
        self.holds.remove(event_id);
    }
}

/// The two tasks a running worker has, and how to reach them.
struct Tasks {
    /// Versions to deploy, each with a fresh run of attempts.
    deploys: mpsc::UnboundedSender<(String, Admission)>,
    /// Word that hosts changed, so the subscription is due to be rebuilt.
    hosts: mpsc::UnboundedSender<()>,
    handles: Vec<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    running: bool,
    subscription: Option<CancellationToken>,
    tasks: Option<Tasks>,
}

#[derive(Clone)]
pub struct SyncWorker {
    inner: Arc<Inner>,
}

struct Inner {
    deps: SyncWorkerDeps,
    state: Mutex<State>,
    /// Cancels downloads and relay lookups when the worker stops.
    cancel: Mutex<CancellationToken>,
}

/// What a deploy of one version came to, short of crashing.
enum Outcome {
    Ready,
    Failed(String),
    Refused { reason: String, msg: &'static str, fields: Fields },
    Interrupted(usize),
}

impl SyncWorker {
    pub fn new(deps: SyncWorkerDeps) -> SyncWorker {
        SyncWorker { inner: Arc::new(Inner { deps, state: Mutex::new(State::default()), cancel: Mutex::new(CancellationToken::new()) }) }
    }

    fn deps(&self) -> &SyncWorkerDeps {
        &self.inner.deps
    }

    fn running(&self) -> bool {
        self.inner.state.lock().running
    }

    fn cancel_token(&self) -> CancellationToken {
        self.inner.cancel.lock().clone()
    }

    async fn db<T: Send + 'static>(&self, f: impl FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static) -> Result<T> {
        self.deps().db.call(f).await
    }

    async fn deploy_log(&self, event_id: &str, level: &'static str, msg: &'static str, fields: Fields) {
        let event_id = event_id.to_string();
        let _ = self.db(move |conn| Ok(write_deploy_log(conn, &event_id, level, msg, fields)?)).await;
    }

    /// Begin syncing: resync everything, subscribe, and deploy what turns up.
    pub async fn start(&self) {
        {
            let mut state = self.inner.state.lock();
            if state.running {
                return;
            }
            state.running = true;
        }
        // A restarted worker needs a fresh token, or every fetch it makes is
        // cancelled before it begins.
        *self.inner.cancel.lock() = CancellationToken::new();

        // Temp files can only be leftovers from a download interrupted by a crash.
        let blobs = self.deps().blobs.clone();
        let _ = tokio::task::spawn_blocking(move || blobs.clear_temp()).await;

        let (deploys, deploy_requests) = mpsc::unbounded_channel();
        let (hosts, host_changes) = mpsc::unbounded_channel();
        let handles = vec![tokio::spawn(self.clone().work_deploys(deploy_requests)), tokio::spawn(self.clone().work_resyncs(host_changes))];
        self.inner.state.lock().tasks = Some(Tasks { deploys, hosts, handles });

        self.restart_subscription().await;
        self.deps().log.info("sync_started", fields! { "relays" => self.deps().nostr.relays().len() });
    }

    /// Stop syncing and release relay connections. Resolves once the deploy
    /// in progress, if any, has left itself resumable.
    pub async fn stop(&self) {
        let tasks = {
            let mut state = self.inner.state.lock();
            if !state.running {
                return;
            }
            state.running = false;
            if let Some(subscription) = state.subscription.take() {
                subscription.cancel();
            }
            state.tasks.take()
        };
        self.inner.cancel.lock().cancel();

        // Dropping the senders is what ends each task, once it is between
        // pieces of work — so before waiting on them, not after.
        if let Some(Tasks { deploys, hosts, handles }) = tasks {
            drop((deploys, hosts));
            futures_util::future::join_all(handles).await;
        }
        self.deps().log.info("sync_stopped", fields! {});
    }

    /// Called when hosts are added, retargeted, or removed: the live
    /// subscription is rebuilt for the new set, a few seconds later.
    ///
    /// Later, because rebuilding it means asking relays for every author's
    /// relay list and reconnecting, and a gateway that lets people add their
    /// own sites takes a host change per site added. Changes are collected
    /// and applied together, and the timer isn't restarted by later ones, so
    /// a steady stream is still applied on schedule rather than put off
    /// forever. Nobody waits on it: the API fetches a newly added site itself.
    pub fn hosts_changed(&self) {
        if let Some(tasks) = &self.inner.state.lock().tasks {
            let _ = tasks.hosts.send(());
        }
    }

    /// Fetch a site's newest manifest now, and deploy it if it isn't ready.
    /// For someone waiting on the answer, so it goes ahead of other work.
    pub async fn sync_site(&self, address: &NsiteAddress) -> Result<()> {
        let cancel = self.cancel_token();
        let stored = match self.deps().nostr.fetch_manifest(address, &cancel).await {
            Some(event) => self.ingest(event).await?,
            None => {
                self.deps().log.debug(
                    "manifest_not_found",
                    fields! { "pubkey" => address.pubkey.as_str(), "identifier" => address.identifier.as_str() },
                );
                false
            }
        };
        // A new version is queued already, and queueing it twice would reset
        // the attempts its first deploy may have spent by now.
        if stored {
            return Ok(());
        }

        // Pick up a version that was stored earlier but never finished deploying.
        let address = address.clone();
        let newest = self.db(move |conn| Ok(newest_event(conn, &address)?)).await?;
        if let Some(newest) = newest.filter(|n| n.status != DeployStatus::Ready) {
            self.enqueue(&newest.event_id, Admission::Fresh);
        }
        Ok(())
    }

    /// Fetch every configured site's newest manifest, then queue whatever
    /// still isn't ready.
    ///
    /// A manifest is addressable, so one filter can ask for a hundred of an
    /// author's sites at once. Asking site by site instead costs a round trip
    /// each, which a gateway with a few thousand sites can't finish inside one
    /// resync interval.
    async fn run_resync(&self) {
        let sites = match self.db(|conn| Ok(list_configured_sites(conn)?)).await {
            Ok(sites) => sites,
            Err(error) => {
                self.deps().log.error("resync_failed", with_err(fields! {}, error));
                return;
            }
        };
        let site_count = sites.len();
        let batches = resync_batches(sites);
        self.deps().log.debug("resync_started", fields! { "sites" => site_count, "queries" => batches.len() });

        let cancel = self.cancel_token();
        let nostr = self.deps().nostr.clone();
        // Every author's relay list in one round trip, so each batch finds
        // its own cached rather than paying for a lookup.
        let authors = dedupe(batches.iter().filter_map(|batch| batch.first()).map(|site| site.pubkey.clone()));
        nostr.authors_relays(&authors, &cancel).await;

        let mut fetches = futures_util::stream::iter(batches)
            .map(|batch| {
                let (nostr, cancel) = (nostr.clone(), cancel.clone());
                async move { nostr.fetch_manifests(&batch, &cancel).await }
            })
            .buffer_unordered(RESYNC_CONCURRENCY);
        while let Some(events) = fetches.next().await {
            if !self.running() {
                return;
            }
            for event in events {
                let id = event.id.clone();
                if let Err(error) = self.ingest(event).await {
                    self.deps().log.warn("resync_ingest_failed", with_err(fields! { "event_id" => id }, error));
                }
            }
        }

        // Versions stored earlier that never finished, including those of
        // sites no relay answered for this time.
        self.retry_incomplete(Admission::Resync).await;
    }

    /// Store a manifest event and queue it for deployment. Whether it was
    /// new, and for a site someone configured.
    pub async fn ingest(&self, event: Event) -> Result<bool> {
        if !is_site_manifest(&event) {
            return Ok(false);
        }

        let address = manifest_address(&event);
        let log = self.deps().log;
        let max_files = self.deps().settings.get().max_site_files;
        let stored = {
            let event = event.clone();
            self.db(move |conn| {
                let configured: Option<i64> = conn
                    .prepare_cached("SELECT id FROM hosts WHERE pubkey = ? AND kind = ? AND identifier = ? AND enabled = 1")?
                    .query_row(params![address.pubkey, address.kind, address.identifier], |row| row.get(0))
                    .optional()?;
                if configured.is_none() {
                    log.debug("manifest_ignored", fields! { "pubkey" => event.pubkey.as_str(), "kind" => event.kind });
                    return Ok(false);
                }
                Ok(store_manifest(conn, &event, max_files)?)
            })
            .await?
        };
        if !stored {
            return Ok(false);
        }

        let address = manifest_address(&event);
        log.info(
            "manifest_received",
            fields! {
                "event_id" => event.id.as_str(),
                "pubkey" => event.pubkey.as_str(),
                "identifier" => address.identifier.as_str(),
                "created_at" => event.created_at,
            },
        );
        self.deploy_log(&event.id, "info", "manifest_received", fields! { "created_at" => event.created_at }).await;

        self.enqueue(&event.id, Admission::Fresh);
        Ok(true)
    }

    /// Queue every site's newest version that isn't ready yet.
    async fn retry_incomplete(&self, admission: Admission) {
        let pending = self
            .db(|conn| {
                let mut ids = Vec::new();
                for site in list_configured_sites(conn)? {
                    if let Some(newest) = newest_event(conn, &site)?.filter(|n| n.status != DeployStatus::Ready) {
                        ids.push(newest.event_id);
                    }
                }
                Ok(ids)
            })
            .await
            .unwrap_or_else(|error| {
                self.deps().log.error("retry_incomplete_failed", with_err(fields! {}, error));
                Vec::new()
            });

        for event_id in pending {
            self.enqueue(&event_id, admission);
        }
    }

    async fn restart_subscription(&self) {
        let token = {
            let mut state = self.inner.state.lock();
            if let Some(previous) = state.subscription.take() {
                previous.cancel();
            }
            if !state.running {
                return;
            }
            let token = CancellationToken::new();
            state.subscription = Some(token.clone());
            token
        };

        let sites = match self.db(|conn| Ok(list_configured_sites(conn)?)).await {
            Ok(sites) => sites,
            Err(error) => {
                self.deps().log.error("subscription_failed", with_err(fields! {}, error));
                return;
            }
        };
        if sites.is_empty() {
            self.deps().log.debug("subscription_idle", fields! { "reason" => "no_hosts" });
            return;
        }

        let worker = self.clone();
        tokio::spawn(async move { worker.run_subscription(sites, token).await });
    }

    async fn run_subscription(&self, sites: Vec<NsiteAddress>, cancel: CancellationToken) {
        let authors = dedupe(sites.iter().map(|site| site.pubkey.clone()));
        let mut kinds: Vec<i64> = Vec::new();
        for site in &sites {
            if SITE_KINDS.contains(&site.kind) && !kinds.contains(&site.kind) {
                kinds.push(site.kind);
            }
        }

        // Watch the authors' own write relays too — that's where they publish.
        let hints = self.deps().nostr.authors_relays(&authors, &cancel).await;
        let hints: Vec<Vec<String>> = authors.iter().map(|a| hints.get(a).cloned().unwrap_or_default()).collect();
        let cap = self.deps().settings.get().max_subscription_relays.max(0) as usize;
        let relays = subscription_relays(self.deps().nostr.relays(), &hints, cap);
        if cancel.is_cancelled() {
            return;
        }

        // A filter can only name so many authors before a relay refuses it,
        // and a REQ can only carry so many filters, so many authors means
        // several subscriptions side by side.
        let since = crate::util::now();
        let filters: Vec<Filter> = authors
            .chunks(SUBSCRIPTION_AUTHOR_BATCH)
            .map(|batch| Filter { kinds: kinds.clone(), authors: batch.to_vec(), since: Some(since), ..Default::default() })
            .collect();
        let requests: Vec<Vec<Filter>> = filters.chunks(FILTERS_PER_REQ).map(<[Filter]>::to_vec).collect();

        self.deps().log.info(
            "subscription_started",
            fields! { "authors" => authors.len(), "relays" => relays.len(), "subscriptions" => requests.len() },
        );

        let mut streams = futures_util::stream::select_all(requests.into_iter().map(|filters| {
            let events = self.deps().nostr.subscribe(filters, &relays, cancel.clone());
            Box::pin(futures_util::stream::unfold(events, |mut events| async move { events.recv().await.map(|event| (event, events)) }))
        }));
        while let Some(event) = streams.next().await {
            let id = event.id.clone();
            if let Err(error) = self.ingest(event).await {
                self.deps().log.error("ingest_failed", with_err(fields! { "event_id" => id }, error));
            }
        }
    }

    /// Queue a version with a fresh run of attempts: everything that calls
    /// this is a reason to believe a deploy that gave up could now succeed.
    fn enqueue(&self, event_id: &str, admission: Admission) {
        if let Some(tasks) = &self.inner.state.lock().tasks {
            let _ = tasks.deploys.send((event_id.to_string(), admission));
        }
    }

    /// Deploy queued versions one at a time, until the worker stops. A version
    /// waiting out a retry's backoff holds up nothing: whatever is ready goes
    /// first, and only an otherwise empty queue actually waits.
    async fn work_deploys(self, mut requests: mpsc::UnboundedReceiver<(String, Admission)>) {
        let mut queue = DeployQueue::default();

        loop {
            while let Ok((event_id, admission)) = requests.try_recv() {
                queue.admit(event_id, admission, Instant::now());
            }
            if !self.running() {
                break;
            }

            if let Some(event_id) = queue.take(Instant::now()) {
                let outcome = match AssertUnwindSafe(self.deploy(&event_id)).catch_unwind().await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(anyhow::anyhow!("the deploy panicked")),
                };
                if AssertUnwindSafe(self.settle(&event_id, outcome, &mut queue)).catch_unwind().await.is_err() {
                    self.deps().log.error("deploy_settle_panicked", fields! { "event_id" => event_id });
                }
                continue;
            }

            tokio::select! {
                request = requests.recv() => match request {
                    Some((event_id, admission)) => {
                        queue.admit(event_id, admission, Instant::now());
                    }
                    None => break,
                },
                _ = sleep_until(queue.soonest()) => {}
            }
        }
    }

    /// Pass over every site on the resync timer, rebuild the subscription a
    /// moment after hosts change, and reconfigure as the settings change. A
    /// pass runs alongside the rest, so a relay list saved mid-pass takes
    /// effect at once.
    async fn work_resyncs(self, mut host_changes: mpsc::UnboundedReceiver<()>) {
        let mut changes = self.deps().settings.subscribe();
        let mut seen = changes.borrow_and_update().clone();
        let mut timer = resync_timer(seen.resync_interval, self.deps().log);
        // Every start is a reason to look: whatever was missed while stopped.
        let mut wanted = true;
        let mut pass: Option<BoxFuture<'static, ()>> = None;
        let mut resubscribe_at: Option<Instant> = None;

        loop {
            if wanted && pass.is_none() && self.running() {
                wanted = false;
                let worker = self.clone();
                pass = Some(Box::pin(async move { worker.run_resync().await }));
            }

            tokio::select! {
                () = async { pass.as_mut().expect("a pass").await }, if pass.is_some() => pass = None,
                change = host_changes.recv() => match change {
                    Some(()) => {
                        resubscribe_at.get_or_insert_with(|| Instant::now() + HOSTS_CHANGED_DEBOUNCE);
                    }
                    None => break,
                },
                _ = sleep_until(resubscribe_at) => {
                    resubscribe_at = None;
                    self.restart_subscription().await;
                }
                _ = timer.tick() => wanted = true,
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let now = changes.borrow_and_update().clone();
                    if now.relays != seen.relays {
                        // Connections to relays that were removed close themselves
                        // once the restarted subscription stops asking them anything.
                        self.deps().nostr.clear_caches();
                        self.restart_subscription().await;
                    } else if now.max_subscription_relays != seen.max_subscription_relays {
                        // Which relays are watched is settled when the
                        // subscription is made.
                        self.restart_subscription().await;
                    }
                    if now.resync_interval != seen.resync_interval {
                        timer = resync_timer(now.resync_interval, self.deps().log);
                    }
                    // New servers or a bigger limit may be exactly what a failed
                    // deploy needed.
                    if now.blossom_fallback_servers != seen.blossom_fallback_servers
                        || now.max_file_size != seen.max_file_size
                        || now.max_site_size != seen.max_site_size
                        || now.max_site_files != seen.max_site_files
                    {
                        self.retry_incomplete(Admission::Retry).await;
                    }
                    seen = now;
                }
            }
        }

        // A pass in progress is abandoned where it is: the cancelled token has
        // already cut its lookups short.
        drop(pass);
    }

    /// What a deploy came to, recorded, and queued again if it is to be tried
    /// again.
    async fn settle(&self, event_id: &str, outcome: Result<Option<Outcome>>, queue: &mut DeployQueue) {
        match outcome {
            Ok(None) => queue.settled(event_id),
            Ok(Some(Outcome::Ready)) => {
                queue.settled(event_id);
                self.finish(event_id, DeployStatus::Ready, None).await;
            }
            Ok(Some(Outcome::Failed(reason))) => self.fail(event_id, &reason, queue).await,
            Ok(Some(Outcome::Refused { reason, msg, fields })) => {
                queue.settled(event_id);
                self.refuse(event_id, &reason, msg, fields).await;
            }
            Ok(Some(Outcome::Interrupted(remaining))) => {
                queue.settled(event_id);
                self.interrupt(event_id, remaining).await;
            }
            Err(error) => {
                if !self.running() {
                    // A consequence of shutting down, not of the version.
                    queue.settled(event_id);
                    self.interrupt(event_id, 0).await;
                    return;
                }
                self.deps().log.error("deploy_crashed", with_err(fields! { "event_id" => event_id }, &error));
                self.fail(event_id, &format!("Deploy failed: {error}"), queue).await
            }
        }
    }

    /// Download every blob a version needs. Only when this completes does the
    /// version become servable, so a host is never left half-updated.
    async fn deploy(&self, event_id: &str) -> Result<Option<Outcome>> {
        let deps = self.deps();
        let id = event_id.to_string();
        let Some(row) = self.db(move |conn| Ok(site_event(conn, &id)?)).await? else {
            return Ok(None);
        };
        if row.status == DeployStatus::Ready {
            return Ok(None);
        }

        // Only the newest version of a site is worth downloading: an author who
        // publishes faster than npanel deploys would otherwise have every
        // version fetched in full, on the gateway's disk rather than their own.
        let address = row.address();
        let newest = self.db(move |conn| Ok(newest_event(conn, &address)?)).await?;
        if let Some(newest) = newest.filter(|n| n.created_at > row.created_at) {
            return Ok(Some(Outcome::Refused {
                reason: "A newer version was published before this one was deployed, so npanel deployed that one instead.".into(),
                msg: "deploy_superseded",
                fields: fields! { "newer" => newest.event_id },
            }));
        }

        let settings = deps.settings.get();
        if row.files_total > settings.max_site_files {
            return Ok(Some(Outcome::Refused {
                reason: format!(
                    "This version has {} files, more than the {} a site may have here. An admin can raise the limit under Settings.",
                    row.files_total, settings.max_site_files
                ),
                msg: "too_many_files",
                fields: fields! { "files" => row.files_total, "limit" => settings.max_site_files },
            }));
        }

        let event: Event = serde_json::from_str(&row.event)?;

        let id = event_id.to_string();
        let manifest = event.clone();
        let files: Vec<(BlobHash, String)> = self
            .db(move |conn| {
                // Left out when the version was stored under a lower limit.
                expand_manifest_files(conn, &manifest)?;
                conn.execute("UPDATE site_events SET status = ?, error = NULL WHERE event_id = ?", params![DeployStatus::FetchingBlobs, id])?;
                Ok(conn
                    .prepare("SELECT sha256, path FROM site_files WHERE event_id = ?")?
                    .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await?;

        // Paths come along because the store is keyed by hash and so can't
        // tell markup from a JPEG, while whether a blob is worth compressing
        // is a question about the file it is served as.
        let compressible: HashSet<BlobHash> = files.iter().filter(|(_, path)| is_compressible(path)).map(|(sha, _)| *sha).collect();
        let hashes = dedupe(files.iter().map(|(sha, _)| *sha));

        self.deploy_log(event_id, "info", "deploy_started", fields! { "files" => row.files_total, "blobs" => hashes.len() }).await;

        // Bytes of this version already on disk. Blobs other sites share count
        // too: the limit is on how big a version is, not on what it costs to add.
        // Looked up and recorded in one pass on the blocking pool, since a
        // version already on disk can be tens of thousands of stats.
        let (blobs, all) = (deps.blobs.clone(), hashes.clone());
        let (present, missing, stored) = self
            .db(move |conn| {
                let (mut present, mut missing, mut stored) = (Vec::new(), Vec::new(), 0u64);
                let tx = conn.transaction()?;
                for sha256 in all {
                    match blobs.size(sha256) {
                        None => missing.push(sha256),
                        Some(size) => {
                            record_blob(&tx, sha256, size)?;
                            stored += size;
                            present.push(sha256);
                        }
                    }
                }
                tx.commit()?;
                Ok((present, missing, stored))
            })
            .await?;

        // Already on disk, but not necessarily compressed.
        for &sha256 in present.iter().filter(|sha| compressible.contains(*sha)) {
            self.compress(event_id, sha256).await;
        }
        let blobs = deps.blobs.clone();
        self.db(move |conn| {
            let tx = conn.transaction()?;
            for &sha256 in &present {
                if let Some(variants) = blobs.variants(sha256) {
                    record_variant_sizes(&tx, sha256, variants)?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?;

        self.set_progress(event_id, (hashes.len() - missing.len()) as i64).await?;

        let max_size = settings.max_site_size as u64;
        if stored > max_size {
            return Ok(Some(oversized(max_size, stored)));
        }

        if missing.is_empty() {
            return Ok(Some(Outcome::Ready));
        }

        let cancel = self.cancel_token();
        let servers = deps.nostr.blob_sources(&event, &settings.blossom_fallback_servers, &cancel).await;

        if servers.is_empty() {
            if !self.running() {
                // The lookup was aborted by the shutdown, not answered with nothing.
                return Ok(Some(Outcome::Interrupted(missing.len())));
            }
            self.deploy_log(event_id, "error", "no_blob_servers", fields! { "missing" => missing.len() }).await;
            return Ok(Some(Outcome::Failed(
                "No Blossom servers to download from. The manifest has no server tags and the author has no kind 10063 list — add fallback servers in Settings."
                    .into(),
            )));
        }

        self.deploy_log(event_id, "info", "downloading_blobs", fields! { "missing" => missing.len(), "servers" => servers.join(" ") })
            .await;

        let already = (hashes.len() - missing.len()) as i64;
        let Downloads { failed, abandoned, bytes, downloaded, gave_up } =
            self.download_all(event_id, missing, &servers, &compressible, already, max_size.saturating_sub(stored)).await;

        // Ahead of the shutdown check: a deploy stopped for its size is
        // finished, and resuming it would only download more of what it can't
        // have. What it did download is nobody else's, and would otherwise sit
        // on disk until someone prunes: an author could publish one oversized
        // version after another.
        if stored + bytes > max_size {
            self.discard(event_id, downloaded).await;
            return Ok(Some(oversized(max_size, stored + bytes)));
        }

        if gave_up {
            return Ok(Some(Outcome::Failed(format!(
                "{} blobs in a row could not be downloaded from {} server(s), so npanel stopped trying the other {abandoned}.",
                failed.len(),
                servers.len(),
            ))));
        }

        if abandoned > 0 {
            // Shutting down mid-deploy. Marking this ready would serve a site
            // whose files aren't all on disk.
            return Ok(Some(Outcome::Interrupted(abandoned + failed.len())));
        }

        if !failed.is_empty() {
            let sample = failed.iter().take(3).map(BlobHash::to_string).collect::<Vec<_>>().join(", ");
            return Ok(Some(Outcome::Failed(format!(
                "{} of {} blobs could not be downloaded from {} server(s): {sample}{}",
                failed.len(),
                hashes.len(),
                servers.len(),
                if failed.len() > 3 { ", …" } else { "" }
            ))));
        }

        Ok(Some(Outcome::Ready))
    }

    /// Download missing blobs with bounded concurrency.
    ///
    /// Nothing new is started once the downloads pass `budget` bytes: a
    /// manifest doesn't say how big its blobs are, so the limit is found by
    /// crossing it, and the downloads under way bound the overshoot. Nor once
    /// [`MAX_FAILURES_IN_A_ROW`] blobs have failed with none succeeding.
    async fn download_all(
        &self,
        event_id: &str,
        missing: Vec<BlobHash>,
        servers: &[String],
        compressible: &HashSet<BlobHash>,
        already: i64,
        budget: u64,
    ) -> Downloads {
        let max_file_size = self.deps().settings.get().max_file_size as u64;
        let mut queue = missing.into_iter();
        let mut downloading = FuturesUnordered::new();
        let (mut failed, mut downloaded, mut bytes, mut ready, mut in_a_row) = (Vec::new(), Vec::new(), 0u64, already, 0);

        loop {
            while downloading.len() < BLOB_CONCURRENCY && self.running() && bytes <= budget && in_a_row < MAX_FAILURES_IN_A_ROW {
                let Some(sha256) = queue.next() else { break };
                let compress = compressible.contains(&sha256);
                downloading.push(async move {
                    let size = self.download_blob(event_id, sha256, servers, max_file_size, compress).await;
                    (sha256, size)
                });
            }
            let Some((sha256, size)) = downloading.next().await else { break };
            match size {
                Some(size) => {
                    bytes += size;
                    ready += 1;
                    in_a_row = 0;
                    downloaded.push(sha256);
                    let _ = self.set_progress(event_id, ready).await;
                }
                None => {
                    in_a_row += 1;
                    failed.push(sha256);
                }
            }
        }

        let gave_up = in_a_row >= MAX_FAILURES_IN_A_ROW && self.running();
        Downloads { failed, abandoned: queue.count(), bytes, downloaded, gave_up }
    }

    /// Delete blobs a refused deploy downloaded, unless another version or a
    /// build has since come to need them.
    async fn discard(&self, event_id: &str, downloaded: Vec<BlobHash>) {
        let (blobs, id) = (self.deps().blobs.clone(), event_id.to_string());
        let result = self
            .db(move |conn| {
                let mut deleted = 0;
                for sha256 in downloaded {
                    let wanted: bool = conn
                        .prepare_cached(
                            "SELECT EXISTS (SELECT 1 FROM site_files WHERE sha256 = ?1 AND event_id <> ?2)
                                 OR EXISTS (SELECT 1 FROM host_build_files WHERE sha256 = ?1)",
                        )?
                        .query_row(params![sha256, id], |r| r.get(0))?;
                    if !wanted {
                        conn.execute("DELETE FROM blobs WHERE sha256 = ?", [sha256])?;
                        blobs.delete(sha256);
                        deleted += 1;
                    }
                }
                Ok(deleted)
            })
            .await;
        match result {
            Ok(deleted) => self.deploy_log(event_id, "info", "blobs_discarded", fields! { "blobs" => deleted }).await,
            Err(error) => self.deps().log.error("blob_discard_failed", with_err(fields! { "event_id" => event_id }, error)),
        }
    }

    /// Try each server in turn for one blob. Returns its size, or `None` if no
    /// server had it.
    async fn download_blob(&self, event_id: &str, sha256: BlobHash, servers: &[String], max_size: u64, compress: bool) -> Option<u64> {
        let cancel = self.cancel_token();

        for server in servers {
            let url = blob_url(server, sha256.hex().as_str());
            match self.deps().blobs.download(&url, sha256, max_size, &cancel).await {
                Ok(size) => {
                    self.deploy_log(event_id, "debug", "blob_downloaded", fields! { "sha256" => sha256, "server" => server.as_str(), "size" => size })
                        .await;
                    if compress {
                        self.compress(event_id, sha256).await;
                    }
                    // Recorded with whichever copies it now has, in one trip.
                    let blobs = self.deps().blobs.clone();
                    let recorded = self
                        .db(move |conn| {
                            record_blob(conn, sha256, size)?;
                            if let Some(variants) = blobs.variants(sha256) {
                                record_variant_sizes(conn, sha256, variants)?;
                            }
                            Ok(())
                        })
                        .await;
                    if let Err(error) = recorded {
                        self.deps().log.error("blob_record_failed", with_err(fields! { "sha256" => sha256 }, error));
                    }
                    return Some(size);
                }
                Err(error) => {
                    let fields = fields! {
                        "sha256" => sha256,
                        "server" => server.as_str(),
                        "reason" => error.reason.as_str(),
                        "status" => error.status,
                        "err_msg" => error.message.as_str(),
                    };
                    self.deps().log.debug("blob_download_failed", fields.clone());
                    self.deploy_log(event_id, "warn", "blob_download_failed", fields).await;
                }
            }
        }

        self.deploy_log(event_id, "error", "blob_unavailable", fields! { "sha256" => sha256, "servers" => servers.len() }).await;
        None
    }

    /// Store compressed copies of a blob. Never fatal: a site served
    /// uncompressed is a slower site rather than a broken one.
    async fn compress(&self, event_id: &str, sha256: BlobHash) {
        let blobs = self.deps().blobs.clone();
        let result = tokio::task::spawn_blocking(move || blobs.ensure_variants(sha256)).await;
        match result {
            Ok(Ok(written)) => {
                if !written.is_empty() {
                    let encodings = written.iter().map(|e| e.as_str()).collect::<Vec<_>>().join(" ");
                    self.deploy_log(event_id, "debug", "blob_compressed", fields! { "sha256" => sha256, "encodings" => encodings }).await;
                }
            }
            Ok(Err(error)) => self.compress_failed(event_id, sha256, error.to_string()).await,
            Err(error) => self.compress_failed(event_id, sha256, error.to_string()).await,
        }
    }

    async fn compress_failed(&self, event_id: &str, sha256: BlobHash, message: String) {
        let fields = fields! { "sha256" => sha256, "err_msg" => message };
        self.deploy_log(event_id, "warn", "blob_compress_failed", fields.clone()).await;
        self.deps().log.warn("blob_compress_failed", fields);
    }

    async fn set_progress(&self, event_id: &str, files_ready: i64) -> Result<()> {
        let id = event_id.to_string();
        self.db(move |conn| Ok(conn.execute("UPDATE site_events SET files_ready = ? WHERE event_id = ?", params![files_ready, id])?))
            .await?;
        Ok(())
    }

    /// Record a failed deploy, and queue another attempt if any are left.
    ///
    /// The version stays `failed` in the meantime, and a retry resumes rather
    /// than restarts, because the blobs of earlier attempts are still on
    /// disk. Each retry waits twice as long as the last. Attempts are counted
    /// per run: once a run is spent the resync re-queues the version once its
    /// hold is up, which is what lets a site recover on its own.
    async fn fail(&self, event_id: &str, reason: &str, queue: &mut DeployQueue) {
        let settings = self.deps().settings.get();
        let limit = settings.deploy_attempts as u32;
        let attempt = queue.attempted(event_id);
        let again = attempt < limit && self.running();
        if !again {
            queue.spent(event_id, Duration::from_secs(settings.resync_interval.max(1) as u64), Instant::now());
        }

        let backoff = self.deps().retry_backoff * 2u32.pow(attempt - 1);

        let mut explanation = reason.to_string();
        if limit > 1 {
            let next = if again { format!("Trying again in {}.", duration(backoff)) } else { "A later sync will try again.".into() };
            explanation = format!("{} Attempt {attempt} of {limit}. {next}", terminate(reason));
        }

        self.finish(event_id, DeployStatus::Failed, Some(&explanation)).await;

        if !again {
            return;
        }
        self.deploy_log(event_id, "info", "deploy_retrying", fields! { "attempt" => attempt + 1, "of" => limit, "wait_ms" => backoff.as_millis() as u64 })
            .await;
        queue.retry(event_id.to_string(), Instant::now() + backoff);
    }

    /// Fail a version for a reason retrying can't fix: it was superseded, or
    /// it breaks a limit.
    async fn refuse(&self, event_id: &str, reason: &str, msg: &'static str, fields: Fields) {
        self.deploy_log(event_id, "warn", msg, fields).await;
        self.finish(event_id, DeployStatus::Failed, Some(reason)).await;
    }

    /// Leave an interrupted deploy incomplete, so the next sync resumes it.
    async fn interrupt(&self, event_id: &str, remaining: usize) {
        let id = event_id.to_string();
        let _ = self
            .db(move |conn| {
                Ok(conn.execute(
                    "UPDATE site_events SET status = ?, error = ? WHERE event_id = ?",
                    params![DeployStatus::Pending, "Deploy was interrupted while npanel was stopping. It resumes on the next sync.", id],
                )?)
            })
            .await;
        self.deploy_log(event_id, "warn", "deploy_interrupted", fields! { "remaining" => remaining }).await;
        self.deps().log.warn("deploy_interrupted", fields! { "event_id" => event_id, "remaining" => remaining });
    }

    async fn finish(&self, event_id: &str, status: DeployStatus, error: Option<&str>) {
        let now = crate::util::now();
        let id = event_id.to_string();
        let err = error.map(str::to_string);
        let ready = status == DeployStatus::Ready;
        let (level, msg, fields) =
            if ready { ("info", "deploy_ready", fields! {}) } else { ("error", "deploy_failed", fields! { "err_msg" => error }) };

        // The verdict is logged in the same transaction as the status it
        // explains, so nobody reading one sees the other missing.
        let site = self
            .db(move |conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "UPDATE site_events SET status = ?, error = ?, ready_at = ? WHERE event_id = ?",
                    params![status, err, ready.then_some(now), id],
                )?;
                write_deploy_log(&tx, &id, level, msg, fields)?;
                prune_deploy_log(&tx, &id)?;
                let site = site_event(&tx, &id)?.map(|row| row.address());
                tx.commit()?;
                Ok(site)
            })
            .await
            .unwrap_or_else(|error| {
                self.deps().log.error("deploy_record_failed", with_err(fields! { "event_id" => event_id }, error));
                None
            });

        if ready {
            self.deps().log.info("deploy_ready", fields! { "event_id" => event_id });

            // The newest ready version may just have changed, and a version is
            // only served through a build of it.
            if let Some(site) = site {
                let builder = self.deps().builder.clone();
                tokio::spawn(async move { builder.site_changed(&site).await });
            }
        } else {
            self.deps().log.error("deploy_failed", fields! { "event_id" => event_id, "err_msg" => error });
        }
    }
}

/// What downloading a version's missing blobs came to.
struct Downloads {
    /// The blobs no server could supply.
    failed: Vec<BlobHash>,
    /// How many were never attempted: the worker stopped, the size budget ran
    /// out, or too many failed in a row.
    abandoned: usize,
    bytes: u64,
    downloaded: Vec<BlobHash>,
    /// Whether it stopped for [`MAX_FAILURES_IN_A_ROW`].
    gave_up: bool,
}

/// Sites grouped into the queries a resync makes: one author per query, since
/// relays are chosen per author from their own list, and at most
/// [`RESYNC_BATCH`] sites each.
fn resync_batches(sites: Vec<NsiteAddress>) -> Vec<Vec<NsiteAddress>> {
    let mut by_author: Vec<(String, Vec<NsiteAddress>)> = Vec::new();
    for site in sites {
        match by_author.iter_mut().find(|(pubkey, _)| *pubkey == site.pubkey) {
            Some((_, group)) => group.push(site),
            None => by_author.push((site.pubkey.clone(), vec![site])),
        }
    }
    by_author.into_iter().flat_map(|(_, group)| group.chunks(RESYNC_BATCH).map(<[NsiteAddress]>::to_vec).collect::<Vec<_>>()).collect()
}

/// The relays the live subscription watches: every configured relay, then
/// the relays authors list for themselves, most-named first, until there are
/// `cap` in all.
///
/// Without a cap, a gateway serving hundreds of authors holds a connection to
/// every relay any of them ever listed. Ranking by how many authors name a
/// relay means what falls off the end is what the fewest sites depend on —
/// and those sites are still found by the resync, minutes later.
fn subscription_relays(configured: Vec<String>, hints: &[Vec<String>], cap: usize) -> Vec<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for relay in hints.iter().flat_map(|list| dedupe(list.iter().cloned())) {
        match counts.iter_mut().find(|(url, _)| *url == relay) {
            Some((_, count)) => *count += 1,
            None => counts.push((relay, 1)),
        }
    }
    // Stable, so relays named equally often keep the order they were seen in.
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));

    let mut relays = dedupe(configured);
    for (relay, _) in counts {
        if relays.len() >= cap {
            break;
        }
        if !relays.contains(&relay) {
            relays.push(relay);
        }
    }
    relays
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The timer for the periodic pass, whose first tick is one interval away.
fn resync_timer(seconds: i64, log: Logger) -> tokio::time::Interval {
    let interval = Duration::from_secs(seconds.max(1) as u64);
    log.debug("resync_scheduled", fields! { "interval_seconds" => interval.as_secs() });
    tokio::time::interval_at(Instant::now() + interval, interval)
}

/// Why a version too big for `max_site_size` was refused.
fn oversized(limit: u64, bytes: u64) -> Outcome {
    Outcome::Refused {
        reason: format!(
            "This version is larger than the {} MB a site may take up here. An admin can raise the limit under Settings.",
            (limit as f64 / 1024f64.powi(2)).round() as i64
        ),
        msg: "site_too_large",
        fields: fields! { "bytes" => bytes, "limit" => limit },
    }
}

/// A wait, as someone reading about it would say it.
fn duration(wait: Duration) -> String {
    let seconds = (wait.as_millis() as f64 / 1000.0).round().max(1.0) as i64;
    if seconds == 1 {
        "a second".into()
    } else {
        format!("{seconds} seconds")
    }
}

/// End a sentence, so another can be appended to it.
fn terminate(text: &str) -> String {
    if text.ends_with(['.', '!', '?', '…']) {
        text.to_string()
    } else {
        format!("{text}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences() {
        assert_eq!(duration(Duration::from_millis(400)), "a second");
        assert_eq!(duration(Duration::from_secs(10)), "10 seconds");
        assert_eq!(terminate("Failed"), "Failed.");
        assert_eq!(terminate("Failed…"), "Failed…");
    }

    #[test]
    fn fresh_versions_go_ahead_of_retries() {
        let mut queue = DeployQueue::default();
        let now = Instant::now();
        queue.admit("old".into(), Admission::Resync, now);
        queue.admit("changed".into(), Admission::Retry, now);
        queue.admit("new".into(), Admission::Fresh, now);
        assert_eq!(queue.take(now).as_deref(), Some("new"));
        assert_eq!(queue.take(now).as_deref(), Some("old"), "the rest in the order they came");
        assert_eq!(queue.take(now).as_deref(), Some("changed"));
        assert_eq!(queue.take(now), None);

        // A retry waiting out its backoff is passed over, and a fresh reason
        // to deploy it brings it forward and to the front.
        queue.retry("failing".into(), now + Duration::from_secs(60));
        queue.admit("other".into(), Admission::Resync, now);
        assert_eq!(queue.take(now).as_deref(), Some("other"));
        assert_eq!(queue.take(now), None);
        assert_eq!(queue.soonest(), Some(now + Duration::from_secs(60)));
        queue.admit("failing".into(), Admission::Fresh, now);
        assert_eq!(queue.take(now).as_deref(), Some("failing"));
    }

    #[test]
    fn a_spent_version_is_held_back_from_the_resync_for_longer_each_time() {
        let mut queue = DeployQueue::default();
        let interval = Duration::from_secs(600);
        let now = Instant::now();

        assert_eq!(queue.attempted("broken"), 1);
        assert_eq!(queue.attempted("broken"), 2);
        queue.spent("broken", interval, now);
        assert!(!queue.admit("broken".into(), Admission::Resync, now + interval / 2), "held for one interval");
        assert!(queue.admit("broken".into(), Admission::Resync, now + interval), "then tried again");
        assert_eq!(queue.take(now + interval).as_deref(), Some("broken"));
        assert_eq!(queue.attempted("broken"), 1, "with a fresh run of attempts");

        queue.spent("broken", interval, now + interval);
        assert!(!queue.admit("broken".into(), Admission::Resync, now + interval * 2), "the second hold is twice as long");
        assert!(queue.admit("broken".into(), Admission::Resync, now + interval * 3));
        queue.entries.clear();

        for _ in 0..20 {
            queue.spent("broken", interval, now);
        }
        assert!(!queue.admit("broken".into(), Admission::Resync, now + MAX_HOLD - Duration::from_secs(1)));
        assert!(queue.admit("broken".into(), Admission::Resync, now + MAX_HOLD), "but never longer than the cap");
        queue.entries.clear();

        // Whatever else asks for it doesn't wait.
        queue.spent("broken", interval, now);
        assert!(queue.admit("broken".into(), Admission::Retry, now));
        queue.entries.clear();
        queue.spent("broken", interval, now);
        assert!(queue.admit("broken".into(), Admission::Fresh, now));
        queue.entries.clear();
        assert!(queue.admit("broken".into(), Admission::Resync, now), "and that clears the hold");
        queue.entries.clear();

        // A deploy that comes to an end forgets it, and so, eventually, does a
        // hold nobody asks about.
        queue.spent("broken", interval, now);
        queue.settled("broken");
        assert!(queue.admit("broken".into(), Admission::Resync, now));
        queue.entries.clear();
        queue.spent("gone", interval, now);
        queue.admit("other".into(), Admission::Resync, now + interval + MAX_HOLD);
        assert!(queue.holds.is_empty());
    }

    fn site(pubkey: &str, identifier: &str) -> NsiteAddress {
        NsiteAddress { pubkey: pubkey.into(), kind: crate::nsite_address::NAMED_SITE_KIND, identifier: identifier.into() }
    }

    #[test]
    fn a_resync_asks_for_an_authors_sites_together() {
        let mut sites: Vec<NsiteAddress> = (0..250).map(|i| site("archive", &format!("site-{i}"))).collect();
        sites.insert(3, site("alice", "blog"));
        sites.push(site("alice", "docs"));

        let batches = resync_batches(sites);
        let shape: Vec<(String, usize)> = batches.iter().map(|batch| (batch[0].pubkey.clone(), batch.len())).collect();
        assert_eq!(shape, [("archive".into(), 100), ("archive".into(), 100), ("archive".into(), 50), ("alice".into(), 2)]);
        assert!(batches.iter().all(|batch| batch.iter().all(|s| s.pubkey == batch[0].pubkey)), "a batch never spans authors");
    }

    #[test]
    fn the_subscription_watches_the_relays_most_authors_name() {
        let hints = vec![
            vec!["wss://rare".to_string(), "wss://popular".into()],
            vec!["wss://popular".into(), "wss://common".into(), "wss://popular".into()],
            vec!["wss://common".into(), "wss://popular".into(), "wss://configured".into()],
        ];
        let configured = vec!["wss://configured".to_string()];
        assert_eq!(subscription_relays(configured.clone(), &hints, 3), ["wss://configured", "wss://popular", "wss://common"]);
        assert_eq!(subscription_relays(configured.clone(), &hints, 10), ["wss://configured", "wss://popular", "wss://common", "wss://rare"]);
        // The admin's own relays are kept whatever the cap.
        let many = vec!["wss://a".to_string(), "wss://b".into()];
        assert_eq!(subscription_relays(many, &hints, 1), ["wss://a", "wss://b"]);
    }
}
