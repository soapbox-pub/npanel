//! `import-plausible`: bring a site's history over from a Plausible server.
//!
//! npanel keeps what Plausible keeps, one row per event and one per visit, so
//! a site's history moves across row for row rather than as the daily totals
//! Plausible's own CSV export reduces it to. The input is two tab-separated
//! files exported from Plausible's ClickHouse with the queries in
//! docs/deployment.md, which do the parts only ClickHouse can: collapsing each
//! visit to its final state and turning location codes into names.
//!
//! Only what happened before npanel began counting the site is imported, so
//! nothing is counted twice, and importing the same files again changes
//! nothing: visits keep their ids, and each event's id is derived from the
//! event.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use super::channel::{channel, ChannelInputs};
use super::request::MISSING_SCROLL_DEPTH;
use super::sessions::{Session, SessionAttributes};
use super::store::{AnalyticsStore, EventKind, EventRow};
use crate::config::Config;
use crate::db::Db;
use crate::log::Logger;

/// Rows written per transaction: small enough that a running server's own
/// writes, every two seconds, never wait long behind one.
const BATCH: usize = 5_000;

/// npanel's visitor and visit ids are 48 bits; Plausible's are 64. Keeping
/// the low bits keeps the same visitors the same and visits apart, with a
/// collision between two visits to one site no likelier than npanel's own.
const ID_MASK: u64 = (1 << 48) - 1;

pub struct Options {
    /// The host to import into.
    pub hostname: String,
    pub sessions: PathBuf,
    pub events: PathBuf,
    /// Hostnames besides the host's own whose visits belong to it.
    pub also: Vec<String>,
    /// Import only what happened before this instant, in place of the host's
    /// first event.
    pub before: Option<NaiveDate>,
    pub dry_run: bool,
}

pub fn import_plausible(config: &Config, log: &Logger, options: &Options) -> Result<()> {
    let db = Db::open(&config.database_path(), Some(log))?;
    let host: Option<(i64, String, bool)> = db.with(|conn| {
        Ok(conn
            .query_row("SELECT id, hostname, analytics FROM hosts WHERE hostname = ?", [options.hostname.trim().to_lowercase()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? == 1))
            })
            .optional()?)
    })?;
    let Some((host_id, hostname, counting)) = host else {
        bail!("No host is named {}. Add it in the dashboard first, or check the spelling.", options.hostname);
    };
    // npanel counts visits over the host's onion address as the host's.
    let onion: Option<String> =
        db.with(|conn| Ok(conn.query_row("SELECT address FROM onion_services WHERE host_id = ?", [host_id], |r| r.get(0)).optional()?))?;

    let mut store = AnalyticsStore::new(crate::db::open_connection(&config.data_dir.join("analytics.sqlite3"))?)?;
    let first_event = store.first_event(host_id)?;
    let cutoff = match options.before {
        Some(date) => Some(date.and_hms_opt(0, 0, 0).map_or(i64::MAX, |t| t.and_utc().timestamp())),
        None => first_event,
    };

    let also: Vec<String> = options.also.iter().cloned().chain(onion).collect();
    let accepted = accepted_hostnames(&hostname, &also);
    let mut import = Import { host_id, cutoff, accepted, dry_run: options.dry_run, ..Import::default() };
    import.sessions(&mut store, &options.sessions)?;
    import.events(&mut store, &options.events)?;

    let verb = if options.dry_run { "Would import" } else { "Imported" };
    println!("{verb} {} visit(s) and {} event(s) into {hostname}.", import.sessions_kept, import.events_kept);
    match (cutoff, options.before) {
        (Some(cutoff), Some(_)) => println!("Left out {} visit(s) that began on or after {}, as asked.", import.sessions_late, format_time(cutoff)),
        (Some(cutoff), None) => println!(
            "Left out {} visit(s) that began on or after {}, when npanel began counting {hostname}, so none is counted twice.",
            import.sessions_late,
            format_time(cutoff)
        ),
        (None, _) => {}
    }
    if !import.other_hostnames.is_empty() {
        let mut others: Vec<_> = import.other_hostnames.iter().collect();
        others.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        println!("Left out visits recorded on other hostnames (add one with --also to import it):");
        for (name, count) in others.iter().take(10) {
            println!("  {name}: {count}");
        }
        if others.len() > 10 {
            println!("  …and {} more.", others.len() - 10);
        }
    }
    if import.custom_events > 0 {
        println!("{} custom event(s) came without their names, which npanel doesn't keep.", import.custom_events);
    }
    if !counting && !options.dry_run {
        println!("Analytics are off for {hostname}: turn them on in the dashboard to see what was imported.");
    }
    Ok(())
}

/// The hostname itself, its `www.` twin either way round, and the others
/// given: its onion address, and any asked for.
fn accepted_hostnames(hostname: &str, also: &[String]) -> HashSet<String> {
    let mut names: HashSet<String> = also.iter().map(|name| name.trim().to_lowercase()).collect();
    names.insert(hostname.to_string());
    match hostname.strip_prefix("www.") {
        Some(bare) => names.insert(bare.to_string()),
        None => names.insert(format!("www.{hostname}")),
    };
    names
}

fn format_time(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0).map_or_else(|| epoch.to_string(), |t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
}

#[derive(Default)]
struct Import {
    host_id: i64,
    cutoff: Option<i64>,
    accepted: HashSet<String>,
    dry_run: bool,
    /// Visits imported, by npanel id: an event is kept only with its visit.
    visits: HashSet<i64>,
    sessions_kept: u64,
    sessions_late: u64,
    events_kept: u64,
    custom_events: u64,
    /// Visits left out for the hostname they were on.
    other_hostnames: HashMap<String, u64>,
}

impl Import {
    fn sessions(&mut self, store: &mut AnalyticsStore, path: &Path) -> Result<()> {
        let mut batch = Vec::with_capacity(BATCH);
        for_each_row(path, SESSION_COLUMNS, |row| {
            let hostname = row.str("hostname");
            if !self.accepted.contains(hostname) {
                *self.other_hostnames.entry(hostname.to_string()).or_default() += 1;
                return Ok(());
            }
            let start = row.int("start")?;
            if self.cutoff.is_some_and(|cutoff| start >= cutoff) {
                self.sessions_late += 1;
                return Ok(());
            }
            let session = session(self.host_id, &row)?;
            self.visits.insert(session.id);
            self.sessions_kept += 1;
            batch.push(session);
            if batch.len() >= BATCH {
                self.write(store, &[], &std::mem::take(&mut batch))?;
            }
            Ok(())
        })?;
        self.write(store, &[], &batch)
    }

    fn events(&mut self, store: &mut AnalyticsStore, path: &Path) -> Result<()> {
        let mut batch = Vec::with_capacity(BATCH);
        // How many identical events have been seen, so that two a visitor
        // really did send in the same second get ids of their own.
        let mut seen: HashMap<[u8; 32], u32> = HashMap::new();
        for_each_row(path, EVENT_COLUMNS, |row| {
            let session_id = (row.uint("session_id")? & ID_MASK) as i64;
            // Its visit was on another hostname, began after the cutoff, or
            // never made it to the export.
            if !self.visits.contains(&session_id) {
                return Ok(());
            }
            let timestamp = row.int("timestamp")?;
            if self.cutoff.is_some_and(|cutoff| timestamp >= cutoff) {
                return Ok(());
            }
            let event = event(self.host_id, session_id, timestamp, &row)?;
            if event.kind == EventKind::Custom {
                self.custom_events += 1;
            }

            let identity = event_identity(&event, row.str("name"));
            let occurrence = seen.entry(identity).or_default();
            *occurrence += 1;
            batch.push((event_id(&identity, *occurrence), event));
            self.events_kept += 1;
            if batch.len() >= BATCH {
                self.write(store, &std::mem::take(&mut batch), &[])?;
            }
            Ok(())
        })?;
        self.write(store, &batch, &[])
    }

    fn write(&self, store: &mut AnalyticsStore, events: &[(i64, EventRow)], sessions: &[Session]) -> Result<()> {
        if self.dry_run || (events.is_empty() && sessions.is_empty()) {
            return Ok(());
        }
        store.write_imported(events, sessions)
    }
}

const SESSION_COLUMNS: &[&str] = &[
    "hostname",
    "session_id",
    "user_id",
    "start",
    "timestamp",
    "entry_page",
    "exit_page",
    "pageviews",
    "events",
    "duration",
    "is_bounce",
    "referrer",
    "source",
    "utm_medium",
    "utm_source",
    "utm_campaign",
    "utm_content",
    "utm_term",
    "click_id_param",
    "country",
    "region",
    "city",
    "device",
    "browser",
    "browser_version",
    "os",
    "os_version",
];

const EVENT_COLUMNS: &[&str] = &["hostname", "name", "timestamp", "user_id", "session_id", "pathname", "engagement_time", "scroll_depth"];

fn session(host_id: i64, row: &Row) -> Result<Session> {
    let text = |name: &str| row.str(name).to_string();
    let (source, utm_medium, utm_source, utm_campaign, click_id_param) =
        (text("source"), text("utm_medium"), text("utm_source"), text("utm_campaign"), text("click_id_param"));
    // Worked out again rather than copied: npanel's rules have moved on from
    // the Plausible that recorded these (AI assistants, for one), and a
    // channel report shouldn't change its mind at the day npanel took over.
    let channel = channel(ChannelInputs {
        source: &source,
        utm_medium: &utm_medium,
        utm_campaign: &utm_campaign,
        utm_source: &utm_source,
        click_id_param: &click_id_param,
    })
    .to_string();
    let timestamp = row.int("timestamp")?;
    Ok(Session {
        id: (row.uint("session_id")? & ID_MASK) as i64,
        host_id,
        user_id: (row.uint("user_id")? & ID_MASK) as i64,
        start: row.int("start")?,
        timestamp,
        last_seen: timestamp,
        entry_page: text("entry_page"),
        exit_page: text("exit_page"),
        pageviews: row.int("pageviews")?,
        events: row.int("events")?,
        duration: row.int("duration")?,
        is_bounce: row.int("is_bounce")? == 1,
        attributes: SessionAttributes {
            referrer: text("referrer"),
            source,
            channel,
            utm_medium,
            utm_source,
            utm_campaign,
            utm_content: text("utm_content"),
            utm_term: text("utm_term"),
            click_id_param,
            // A FixedString(2) with no country in it is two NULs.
            country: row.str("country").trim_matches('\0').to_string(),
            region: text("region"),
            city: text("city"),
            device: device(row.str("device")).to_string(),
            browser: text("browser"),
            browser_version: text("browser_version"),
            os: text("os"),
            os_version: text("os_version"),
        },
    })
}

/// Plausible once told laptops from desktops by the width of the window;
/// npanel, reading the user agent, can't, and calls both desktops.
fn device(name: &str) -> &str {
    match name {
        "Laptop" => "Desktop",
        other => other,
    }
}

fn event(host_id: i64, session_id: i64, timestamp: i64, row: &Row) -> Result<EventRow> {
    let kind = match row.str("name") {
        "pageview" => EventKind::Pageview,
        "engagement" => EventKind::Engagement,
        _ => EventKind::Custom,
    };
    // Plausible writes 0 where npanel writes "none reported", on everything
    // but engagement events, and npanel's queries read the one it writes.
    let (engagement_time, scroll_depth) = match kind {
        EventKind::Engagement => {
            let depth = row.int("scroll_depth")?;
            (row.int("engagement_time")?, if (0..=100).contains(&depth) { depth } else { MISSING_SCROLL_DEPTH })
        }
        _ => (0, MISSING_SCROLL_DEPTH),
    };
    Ok(EventRow {
        host_id,
        timestamp,
        kind,
        session_id,
        user_id: (row.uint("user_id")? & ID_MASK) as i64,
        pathname: row.str("pathname").to_string(),
        engagement_time,
        scroll_depth,
    })
}

/// Everything that makes one event this one, hashed.
fn event_identity(event: &EventRow, name: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [event.session_id, event.user_id, event.timestamp, event.engagement_time, event.scroll_depth] {
        hash.update(part.to_le_bytes());
    }
    for text in [name, &event.pathname] {
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text.as_bytes());
    }
    hash.finalize().into()
}

/// An id for the `occurrence`th event with this identity, in npanel's 48 bits.
fn event_id(identity: &[u8; 32], occurrence: u32) -> i64 {
    let digest: [u8; 32] = Sha256::new().chain_update(identity).chain_update(occurrence.to_le_bytes()).finalize().into();
    let mut bytes = [0u8; 8];
    bytes[..6].copy_from_slice(&digest[..6]);
    i64::from_le_bytes(bytes)
}

/// One row of an export, read by column name.
struct Row<'a> {
    columns: &'a HashMap<String, usize>,
    fields: &'a [String],
    path: &'a Path,
    line: usize,
}

impl Row<'_> {
    fn str(&self, name: &str) -> &str {
        self.columns.get(name).and_then(|i| self.fields.get(*i)).map_or("", String::as_str)
    }

    fn int(&self, name: &str) -> Result<i64> {
        self.str(name).parse().with_context(|| self.bad(name))
    }

    fn uint(&self, name: &str) -> Result<u64> {
        self.str(name).parse().with_context(|| self.bad(name))
    }

    fn bad(&self, name: &str) -> String {
        format!(
            "Line {} of {} has {:?} for {name}, which should be a whole number. Export it again with the query in docs/deployment.md.",
            self.line,
            self.path.display(),
            self.str(name)
        )
    }
}

/// Read a `TabSeparatedWithNames` file from ClickHouse, row by row, after
/// checking its header names every column in `required`.
fn for_each_row(path: &Path, required: &[&str], mut f: impl FnMut(Row) -> Result<()>) -> Result<()> {
    let file = File::open(path).with_context(|| format!("Couldn't open {}.", path.display()))?;
    let mut lines = BufReader::new(file).lines();
    let header = lines.next().transpose()?.unwrap_or_default();
    let columns: HashMap<String, usize> = header.split('\t').enumerate().map(|(i, name)| (unescape(name), i)).collect();
    let missing: Vec<&str> = required.iter().copied().filter(|name| !columns.contains_key(*name)).collect();
    if !missing.is_empty() {
        bail!(
            "{} has no column named {}. Export it with the query in docs/deployment.md, in ClickHouse's TabSeparatedWithNames format.",
            path.display(),
            missing.join(", ")
        );
    }
    for (index, line) in lines.enumerate() {
        let line = line.with_context(|| format!("Couldn't read {}.", path.display()))?;
        if line.is_empty() {
            continue;
        }
        let fields: Vec<String> = line.split('\t').map(unescape).collect();
        f(Row { columns: &columns, fields: &fields, path, line: index + 2 })?;
    }
    Ok(())
}

/// Undo ClickHouse's escaping in a TabSeparated field. `\N`, its null, never
/// appears in these exports, whose columns are all non-nullable.
fn unescape(field: &str) -> String {
    if !field.contains('\\') {
        return field.to_string();
    }
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSIONS: &str = "hostname\tsession_id\tuser_id\tstart\ttimestamp\tentry_page\texit_page\tpageviews\tevents\tduration\tis_bounce\treferrer\tsource\tutm_medium\tutm_source\tutm_campaign\tutm_content\tutm_term\tclick_id_param\tcountry\tregion\tcity\tdevice\tbrowser\tbrowser_version\tos\tos_version
example.com\t18446744073709551615\t1000\t1000\t1100\t/\t/about\t2\t2\t100\t0\tnews.ycombinator.com\tHacker News\t\t\t\t\t\t\tUS\tTexas\tAustin\tLaptop\tFirefox\t140.0\tGNU/Linux\t
www.example.com\t2\t2000\t2000\t2000\t/a\\tb\t/a\\tb\t1\t1\t0\t1\t\t\t\t\t\t\t\t\t\0\0\t\t\tMobile\tSafari\t17.5\tiOS\t17.5
other.example\t3\t3000\t1500\t1500\t/\t/\t1\t1\t0\t1\t\t\t\t\t\t\t\t\tDE\t\t\tDesktop\tChrome\t140.0\tWindows\t10
example.com\t4\t4000\t5000\t5000\t/\t/\t1\t1\t0\t1\t\t\t\t\t\t\t\t\tDE\t\t\tDesktop\tChrome\t140.0\tWindows\t10
";

    const EVENTS: &str = "hostname\tname\ttimestamp\tuser_id\tsession_id\tpathname\tengagement_time\tscroll_depth
example.com\tpageview\t1000\t1000\t18446744073709551615\t/\t0\t0
example.com\tengagement\t1050\t1000\t18446744073709551615\t/\t40000\t80
example.com\tpageview\t1100\t1000\t18446744073709551615\t/about\t0\t0
example.com\tSignup\t1100\t1000\t18446744073709551615\t/about\t0\t0
example.com\tSignup\t1100\t1000\t18446744073709551615\t/about\t0\t0
www.example.com\tpageview\t2000\t2000\t2\t/a\\tb\t0\t0
other.example\tpageview\t1500\t3000\t3\t/\t0\t0
example.com\tpageview\t5000\t4000\t4\t/\t0\t0
";

    fn setup() -> (tempfile::TempDir, AnalyticsStore, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let store = AnalyticsStore::new(rusqlite::Connection::open(dir.path().join("a.sqlite3")).unwrap()).unwrap();
        let (sessions, events) = (dir.path().join("sessions.tsv"), dir.path().join("events.tsv"));
        std::fs::write(&sessions, SESSIONS).unwrap();
        std::fs::write(&events, EVENTS).unwrap();
        (dir, store, sessions, events)
    }

    fn run(store: &mut AnalyticsStore, sessions: &Path, events: &Path, cutoff: Option<i64>) -> Import {
        let mut import = Import { host_id: 7, cutoff, accepted: accepted_hostnames("example.com", &[]), ..Import::default() };
        import.sessions(store, sessions).unwrap();
        import.events(store, events).unwrap();
        import
    }

    fn count(dir: &Path, sql: &str) -> i64 {
        rusqlite::Connection::open(dir.join("a.sqlite3")).unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn imports_a_sites_own_visits_before_the_cutoff() {
        let (dir, mut store, sessions, events) = setup();
        let import = run(&mut store, &sessions, &events, Some(4000));
        assert_eq!((import.sessions_kept, import.sessions_late, import.events_kept, import.custom_events), (2, 1, 6, 2));
        assert_eq!(import.other_hostnames.get("other.example"), Some(&1));

        let stored = store.open_sessions(0).unwrap();
        let first = stored.iter().find(|s| s.start == 1000).unwrap();
        // 64-bit ids fit in npanel's 48.
        assert_eq!(first.id, ID_MASK as i64);
        assert_eq!((first.pageviews, first.duration, first.is_bounce), (2, 100, false));
        assert_eq!((first.attributes.source.as_str(), first.attributes.channel.as_str()), ("Hacker News", "Organic Social"));
        assert_eq!((first.attributes.device.as_str(), first.attributes.city.as_str()), ("Desktop", "Austin"));
        let second = stored.iter().find(|s| s.start == 2000).unwrap();
        assert_eq!((second.entry_page.as_str(), second.attributes.country.as_str()), ("/a\tb", ""));
        assert_eq!(second.attributes.channel, "Direct");

        let d = dir.path();
        assert_eq!(count(d, "SELECT COUNT(*) FROM events WHERE kind = 0"), 3);
        // The same custom event twice in one second is two events.
        assert_eq!(count(d, "SELECT COUNT(*) FROM events WHERE kind = 2"), 2);
        assert_eq!(count(d, "SELECT COUNT(*) FROM events WHERE kind = 0 AND scroll_depth = 255 AND engagement_time = 0"), 3);
        assert_eq!(count(d, "SELECT scroll_depth FROM events WHERE kind = 1"), 80);
        assert_eq!(store.first_event(7).unwrap(), Some(1000));
    }

    #[test]
    fn importing_again_changes_nothing() {
        let (dir, mut store, sessions, events) = setup();
        run(&mut store, &sessions, &events, None);
        let counts = || (count(dir.path(), "SELECT COUNT(*) FROM events"), count(dir.path(), "SELECT COUNT(*) FROM sessions"));
        let first = counts();
        assert_eq!(first, (7, 3));
        run(&mut store, &sessions, &events, None);
        assert_eq!(counts(), first);
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let (dir, mut store, sessions, events) = setup();
        let mut import = Import { host_id: 7, accepted: accepted_hostnames("example.com", &[]), dry_run: true, ..Import::default() };
        import.sessions(&mut store, &sessions).unwrap();
        import.events(&mut store, &events).unwrap();
        assert_eq!((import.sessions_kept, import.events_kept), (3, 7));
        assert_eq!(count(dir.path(), "SELECT COUNT(*) FROM events"), 0);
    }

    #[test]
    fn names_missing_columns() {
        let (dir, mut store, sessions, _) = setup();
        let events = dir.path().join("bad.tsv");
        std::fs::write(&events, "hostname\tname\n").unwrap();
        let mut import = Import { host_id: 7, accepted: accepted_hostnames("example.com", &[]), ..Import::default() };
        import.sessions(&mut store, &sessions).unwrap();
        let error = import.events(&mut store, &events).unwrap_err().to_string();
        assert!(error.contains("timestamp, user_id, session_id, pathname, engagement_time, scroll_depth"), "{error}");
    }

    #[test]
    fn imports_into_a_host_by_name_up_to_its_first_event() {
        let (dir, _, sessions, events) = setup();
        let config = Config {
            source: dir.path().join("npanel.toml"),
            port: 0,
            bind_address: std::net::Ipv4Addr::LOCALHOST.into(),
            tls_check_port: 0,
            https_port: None,
            dashboard_host: "localhost".into(),
            log_level: crate::log::LogLevel::Error,
            data_dir: dir.path().to_path_buf(),
        };
        let db = Db::open(&config.database_path(), None).unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO hosts (id, hostname, pubkey, kind, created_by, created_at, updated_at, analytics) VALUES (7, 'example.com', '', 15128, '', 0, 0, 1)",
                [],
            )?;
            // Visits over the host's onion are the host's.
            conn.execute("INSERT INTO onion_services (host_id, address, secret_key, created_at) VALUES (7, 'other.example', '', 0)", [])?;
            Ok(())
        })
        .unwrap();
        // npanel began counting at 4500: the visit at 5000 is its own already.
        let mut store = AnalyticsStore::new(rusqlite::Connection::open(dir.path().join("analytics.sqlite3")).unwrap()).unwrap();
        store.write_imported(&[(1, EventRow { host_id: 7, timestamp: 4500, kind: EventKind::Pageview, session_id: 99, user_id: 99, pathname: "/".into(), engagement_time: 0, scroll_depth: 255 })], &[]).unwrap();
        drop(store);

        let options = Options { hostname: "Example.com".into(), sessions, events, also: Vec::new(), before: None, dry_run: false };
        import_plausible(&config, &crate::log::Logger::new(crate::log::LogLevel::Error), &options).unwrap();
        let d = dir.path().join("analytics.sqlite3");
        let count = |sql: &str| -> i64 { rusqlite::Connection::open(&d).unwrap().query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT COUNT(*) FROM sessions WHERE host_id = 7"), 3);
        assert_eq!(count("SELECT COUNT(*) FROM sessions WHERE start = 5000"), 0);
        // Seven of the file's, and npanel's own.
        assert_eq!(count("SELECT COUNT(*) FROM events WHERE host_id = 7"), 8);

        let options = Options { hostname: "nowhere.example".into(), ..options };
        let error = import_plausible(&config, &crate::log::Logger::new(crate::log::LogLevel::Error), &options).unwrap_err().to_string();
        assert!(error.starts_with("No host is named nowhere.example."), "{error}");
    }

    #[test]
    fn accepts_the_www_twin() {
        assert!(accepted_hostnames("www.example.com", &[]).contains("example.com"));
        assert!(accepted_hostnames("example.com", &["App".into()]).contains("app"));
    }
}
