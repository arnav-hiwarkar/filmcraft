//! Offline media and relinking (File ▸ Link Media…, Make Offline…).
//!
//! - **Identity.** Imports record each file's size and a fast content fingerprint
//!   ([`MediaIdentity`]: a hash of the size, the first MiB and the last MiB). A relink candidate
//!   whose fingerprint differs is refused unless forced, so a different take with the same name
//!   can't silently replace the original.
//! - **Offline detection.** Opening a project checks that every file exists ([`scan`]); missing
//!   items render the offline slate (the media pool) and the frontend shows the Link Media dialog.
//!   With [`MediaCheck::background`] on (the desktop app), the check after an open, a recovery or
//!   an import runs on a worker thread, so a slow network share never holds up the interface; the
//!   result is applied when the frontend (or the next command) polls ([`Session::poll_media_check`]).
//! - **Matching.** [`check_candidate`] compares a candidate with the clip: file name, extension,
//!   fingerprint ("Clip ID"), duration, media start (timecode) and stream metadata.
//! - **Relink others automatically.** Linking one file derives a folder remap (the old path's
//!   prefix → the new one) and applies it to every other missing file, checking each one.
//! - **Search.** [`search`] walks a folder for files named like the missing ones.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use filmcraft_media::MediaInfo;
use filmcraft_project::{FileRecord, ItemId, ItemKind, MediaIdentity, MediaRef, Project};
use filmcraft_time::Tick;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::commands::{CommandSpec, always, bad, bool_p, str_p, u64_p};
use crate::media_pool::OfflineChange;
use crate::media_watch::{Look, look, proxied_path};
use crate::{EngineError, MediaPool, Result, Services, Session};

/// Bytes hashed at each end of the file.
pub const FINGERPRINT_SPAN: usize = 1 << 20;

/// A command-visible reason that lets the Link Media UI offer an explicit review step.
pub const SCRIPT_MARKS_RELINK_REVIEW: &str = "Script marks require review";

/// 64-bit hash of `size`, `head` and `tail` (a simple multiply–xorshift over 8-byte words).
pub fn fingerprint(size: u64, head: &[u8], tail: &[u8]) -> u64 {
    let mut h: u64 = 0x243f_6a88_85a3_08d3 ^ size.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let mut mix = |w: u64| {
        h = (h ^ w).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= h >> 29;
    };
    for part in [head, tail] {
        let (chunks, r) = part.as_chunks::<8>();
        for c in chunks {
            mix(u64::from_le_bytes(*c));
        }
        let mut last = [0u8; 8];
        last[..r.len()].copy_from_slice(r);
        mix(u64::from_le_bytes(last) ^ (r.len() as u64) << 56);
        mix(part.len() as u64);
    }
    h
}

/// Identity of bytes already in memory (import).
pub fn identity_of_bytes(b: &[u8]) -> MediaIdentity {
    let size = b.len() as u64;
    let head = &b[..b.len().min(FINGERPRINT_SPAN)];
    let tail = if b.len() > 2 * FINGERPRINT_SPAN { &b[b.len() - FINGERPRINT_SPAN..] } else { &b[head.len()..] };
    MediaIdentity { size, fingerprint: fingerprint(size, head, tail) }
}

/// Identity of a file, reading at most 2 MiB of it.
pub fn identity_of(services: &dyn Services, path: &str) -> std::io::Result<MediaIdentity> {
    identity_read(services.file_size(path)?, |offset, len| services.read_range(path, offset, len))
}

/// Identity of the bytes `reader` reads, reading at most 2 MiB of them: those of the file it holds
/// open, whatever its path names by now.
pub fn identity_of_reader(reader: &dyn filmcraft_media::ByteReader) -> std::io::Result<MediaIdentity> {
    identity_read(reader.len(), |offset, len| filmcraft_media::reader::read_range(reader, offset, len))
}

/// Identity of `size` bytes, `read(offset, len)` giving up to `len` of them from `offset`.
fn identity_read(size: u64, read: impl Fn(u64, usize) -> std::io::Result<Vec<u8>>) -> std::io::Result<MediaIdentity> {
    let n = FINGERPRINT_SPAN as u64;
    let head = read(0, FINGERPRINT_SPAN)?;
    let tail = read(if size > 2 * n { size - n } else { head.len() as u64 }, FINGERPRINT_SPAN)?;
    Ok(MediaIdentity { size, fingerprint: fingerprint(size, &head, &tail) })
}

/// What the Link Media dialog lists.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OfflineState {
    /// Missing or offline items found by the last scan (by item id).
    pub missing: Vec<ItemId>,
    /// The frontend should show the Link Media dialog (set when a project opens with missing
    /// media; cleared by relinking everything, Offline All or Cancel).
    pub prompt: bool,
}

/// One missing / offline media item.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Missing {
    pub item: u64,
    pub name: String,
    pub file_name: String,
    pub path: String,
    /// `missing` (file not found), `offline` (made offline), `proxyMissing` (only the proxy) or
    /// `proxyStale` (the proxy was made from another file than the one the item reads now).
    pub status: &'static str,
    pub duration: i64,
    pub start_timecode: Option<i64>,
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

/// Every media item whose file is missing (or that was made offline), or whose proxy is missing or
/// stale, in project order. A stored path the media pool does not follow ([`MediaPool::follow`])
/// counts as missing.
pub fn scan(p: &Project, pool: &MediaPool, services: &dyn Services) -> Vec<Missing> {
    scan_items(p.items.values(), |path| file_exists(pool, services, path))
}

/// Whether the stored `path` names a file the media pool may open.
fn file_exists(pool: &MediaPool, services: &dyn Services, path: &str) -> bool {
    pool.follow(path).is_ok_and(|file| services.file_size(&file).is_ok())
}

/// [`scan`] of `items`, with `exists` telling whether a stored path names a file. A proxy is
/// asked about only when its media file exists.
pub(crate) fn scan_items<'a>(items: impl IntoIterator<Item = &'a filmcraft_project::ProjectItem>, mut exists: impl FnMut(&str) -> bool) -> Vec<Missing> {
    let mut out = Vec::new();
    for it in items {
        let ItemKind::Media(m) = &it.kind else { continue };
        let MediaRef::File { path } = &m.media else { continue };
        let status = if m.offline {
            "offline"
        } else if !exists(path) {
            "missing"
        } else if let Some(MediaRef::File { path: pp }) = &m.proxy
            && !exists(pp)
        {
            "proxyMissing"
        } else if m.proxy_is_stale() {
            "proxyStale"
        } else {
            continue;
        };
        out.push(Missing {
            item: it.id.0,
            name: it.name.clone(),
            file_name: file_name(path).to_string(),
            path: path.clone(),
            status,
            duration: m.info.duration.0,
            start_timecode: m.info.start_timecode,
        });
    }
    out
}

/// Rescan and remember the result. Returns the list. A background check still running asked
/// its questions earlier: it is stopped, and what it still had to do is done with this list, so
/// no later poll puts its older answers back.
pub fn refresh(s: &mut Session) -> Vec<Missing> {
    let pending = s.media_check.pending.take();
    let mut then = pending.and_then(|p| p.retire(s.document_epoch));
    if std::mem::take(&mut s.media_check.saved_reads) {
        then.get_or_insert_with(Then::default).saved_reads = true;
    }
    let (pool, services) = (s.media.clone(), s.services.clone());
    let mut asked: HashMap<String, bool> = HashMap::new();
    let mut exists = |path: &str| *asked.entry(path.to_string()).or_insert_with(|| file_exists(&pool, &*services, path));
    let mut list = scan_items(s.project.items.values(), &mut exists);
    remember(s, &list);
    if let Some(then) = then {
        let saved_reads = then.saved_reads;
        finish(s, &list, then, None);
        // a proxy is listed out of date by the records the open's reads gave
        if saved_reads {
            list = scan_items(s.project.items.values(), &mut exists);
        }
    }
    list
}

/// Before a command that acts on [`OfflineState::missing`]: while a background check still runs,
/// or the last one could not finish, the list is not complete, so the scan runs on the spot
/// ([`refresh`], which takes over a running check). These are explicit actions, like Link Media,
/// so the scan runs where they do.
fn take_over_check(s: &mut Session) {
    if s.media_check.pending.is_some() || s.media_check.unchecked {
        refresh(s);
    }
}

fn remember(s: &mut Session, list: &[Missing]) {
    s.media_check.unchecked = false;
    s.offline.missing = list.iter().filter(|m| matches!(m.status, "missing" | "offline")).map(|m| ItemId(m.item)).collect();
}

/// Each stored path a scan asked about → whether it named a file.
type Probes = HashMap<String, bool>;

/// What a worker asks about a project, taken from it where the check starts, so a worker held up
/// by a slow share keeps no copy of the project or the media pool.
pub(crate) struct ToAsk {
    /// Each media file not made offline, in project order: its stored path and the file the pool
    /// opens there (None: a path it does not follow, which is missing), and the same of its proxy.
    files: Vec<(Followed, Option<Followed>)>,
    /// The stored paths whose stats the check's work needs ([`to_look`]), with the files the pool
    /// opens there.
    looks: Vec<Followed>,
}

/// A stored path and the file the media pool opens there (None: it does not follow the path).
type Followed = (String, Option<String>);

impl ToAsk {
    /// What [`scan`] of `p` asks, plus the stats of the files at stored paths `looks`
    /// ([`to_look`]). Following a path reads no file.
    pub(crate) fn of(p: &Project, pool: &MediaPool, looks: &BTreeSet<String>) -> ToAsk {
        let follow = |path: &str| (path.to_string(), pool.follow(path).ok());
        let mut files = Vec::new();
        for it in p.items.values() {
            let ItemKind::Media(m) = &it.kind else { continue };
            let MediaRef::File { path } = &m.media else { continue };
            if m.offline {
                continue;
            }
            let proxy = match &m.proxy {
                Some(MediaRef::File { path }) => Some(follow(path)),
                _ => None,
            };
            files.push((follow(path), proxy));
        }
        ToAsk { files, looks: looks.iter().map(|path| follow(path)).collect() }
    }
}

/// Each stored path of [`ToAsk::looks`] → the stat of the file there (None: no file there).
type Looks = HashMap<String, Option<Look>>;

/// What a worker found out: [`Probes`] and [`Looks`].
pub(crate) struct Answers {
    pub(crate) probes: Probes,
    looks: Looks,
}

/// The answers [`scan`] gets to `ask`'s questions (the worker thread's half of the check), or
/// `None` once `stop` is set: it is looked at before each question, so a check that was replaced
/// stops asking. A question another worker of the session is still waiting on the file system for
/// is not asked again: this one waits for that answer ([`InFlight`]).
///
/// One answer per stored path per check: items that share a path get the same answer, where
/// [`scan`] asks once per item, so a file that appears or vanishes during the check can classify
/// such items differently there but never here.
pub(crate) fn probe(ask: &ToAsk, services: &dyn Services, in_flight: &InFlight, stop: &AtomicBool) -> Option<Answers> {
    let mut probes = Probes::new();
    let mut exists = |(path, file): &Followed| -> Option<bool> {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(&there) = probes.get(path) {
            return Some(there);
        }
        let there = match file {
            Some(file) => in_flight.there(file, stop, || services.file_size(file).is_ok())?,
            None => false,
        };
        probes.insert(path.clone(), there);
        Some(there)
    };
    for (media, proxy) in &ask.files {
        if exists(media)?
            && let Some(proxy) = proxy
        {
            exists(proxy)?;
        }
    }
    // A path the scan found no file at is not looked at again; one it did not ask about (made-offline
    // media, whose saved record an open keeps) is.
    let mut looks = Looks::new();
    for (path, file) in &ask.looks {
        let seen = match file {
            Some(file) if probes.get(path) != Some(&false) => in_flight.look(file, stop, || {
                let seen = look(file);
                #[cfg(test)]
                in_flight.run_after_look(file);
                seen
            })?,
            _ => None,
        };
        looks.insert(path.clone(), seen);
    }
    (!stop.load(Ordering::Relaxed)).then_some(Answers { probes, looks })
}

/// The file questions a session's workers are waiting on the file system for, by the file asked
/// about, whatever the question (is it there, or its stat for a proxy's record). A check replaced
/// while its worker waits on a slow share leaves that worker behind (it cannot be stopped inside a
/// file call); the checks after it wait for that call to end instead of making another about the
/// same file, and leave when stopped, so however often a check is replaced, one call per file is in
/// flight and one thread waits in it.
#[derive(Default)]
pub(crate) struct InFlight {
    asked: Mutex<HashMap<String, Arc<Answer>>>,
    /// Called on a worker after each stat for a proxy's record, still in flight (tests hold it there).
    #[cfg(test)]
    pub(crate) after_look: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
}

/// The answer to a question in flight about a file.
enum Reply {
    /// Whether the file is there.
    There(bool),
    /// Its stat for a proxy's record ([`look`]).
    Looked(Option<Look>),
}

/// The answer to a question in flight, given once by the worker that asked it.
struct Answer {
    state: Mutex<Asking>,
    given: Condvar,
}

enum Asking {
    Waiting,
    Given(Reply),
    /// The worker asking died in the call: the next to ask asks again.
    Abandoned,
}

/// How long a worker waiting for another's answer goes between looks at its stop flag.
const STOP_LOOK: std::time::Duration = std::time::Duration::from_millis(50);

impl InFlight {
    /// Whether `file` is there ([`Self::ask`]).
    fn there(&self, file: &str, stop: &AtomicBool, question: impl FnOnce() -> bool) -> Option<bool> {
        self.ask(
            file,
            stop,
            || Reply::There(question()),
            |reply| match reply {
                Reply::There(there) => Some(*there),
                Reply::Looked(_) => None,
            },
        )
    }

    /// The stat of `file` for a proxy's record ([`Self::ask`]).
    fn look(&self, file: &str, stop: &AtomicBool, question: impl FnOnce() -> Option<Look>) -> Option<Option<Look>> {
        self.ask(
            file,
            stop,
            || Reply::Looked(question()),
            |reply| match reply {
                Reply::Looked(seen) => Some(seen.clone()),
                Reply::There(_) => None,
            },
        )
    }

    #[cfg(test)]
    fn run_after_look(&self, file: &str) {
        let hook = self.after_look.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(hook) = hook {
            hook(file);
        }
    }

    /// `question` about `file`, asked by this worker when no call about `file` is in flight. While
    /// one is, it waits for it to end: the same question takes its answer; another question (or a
    /// call whose worker died) is asked once it has ended. `None` once `stop` is set: it is looked
    /// at before each call is made, and while waiting, so a replaced check makes no new call.
    fn ask<T>(&self, file: &str, stop: &AtomicBool, question: impl FnOnce() -> Reply, mine: impl Fn(&Reply) -> Option<T>) -> Option<T> {
        let mut question = Some(question);
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let (answer, asking) = {
                let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
                match asked.get(file) {
                    Some(answer) => (answer.clone(), false),
                    None => {
                        let answer = Arc::new(Answer { state: Mutex::new(Asking::Waiting), given: Condvar::new() });
                        asked.insert(file.to_string(), answer.clone());
                        (answer, true)
                    }
                }
            };
            if asking {
                let asker = Asker { in_flight: self, file, answer };
                let reply = question.take().map(|q| q())?;
                let value = mine(&reply);
                asker.give(reply);
                return value;
            }
            let mut state = answer.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                match &*state {
                    Asking::Given(reply) => match mine(reply) {
                        Some(value) => return Some(value),
                        // another question about the file: its call has ended, so ask ours
                        None => break,
                    },
                    Asking::Abandoned => break,
                    Asking::Waiting => {}
                }
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
                state = answer.given.wait_timeout(state, STOP_LOOK).unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }
}

/// The worker asking a question in flight. Given its answer, or dropped unanswered (a panic in the
/// call), it takes the question out of flight, then wakes the workers waiting for it, so one that
/// asks again next finds no call in flight.
struct Asker<'a> {
    in_flight: &'a InFlight,
    file: &'a str,
    answer: Arc<Answer>,
}

impl Asker<'_> {
    fn out_of_flight(&self) {
        let mut asked = self.in_flight.asked.lock().unwrap_or_else(PoisonError::into_inner);
        if asked.get(self.file).is_some_and(|a| Arc::ptr_eq(a, &self.answer)) {
            asked.remove(self.file);
        }
    }

    fn give(self, reply: Reply) {
        self.out_of_flight();
        *self.answer.state.lock().unwrap_or_else(PoisonError::into_inner) = Asking::Given(reply);
        // dropped: wakes the waiters
    }
}

impl Drop for Asker<'_> {
    fn drop(&mut self) {
        self.out_of_flight();
        let mut state = self.answer.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, Asking::Waiting) {
            *state = Asking::Abandoned;
        }
        drop(state);
        self.answer.given.notify_all();
    }
}

#[cfg(test)]
impl InFlight {
    /// How many workers wait for a call about a file another made.
    pub(crate) fn waiting(&self) -> usize {
        // each answer in flight is held by the map, its asker and each worker waiting for it
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).values().map(|a| Arc::strong_count(a).saturating_sub(2)).sum()
    }
}

/// The missing-media check after an open, a recovery or an import ([`Session::media_check`]).
#[derive(Default)]
pub struct MediaCheck {
    /// Run the check on a worker thread and apply it on [`Session::poll_media_check`] (a frontend
    /// with a frame loop: the desktop app). Off, the check runs where it is asked for; the web
    /// build has no threads and always does.
    pub background: bool,
    pending: Option<Pending>,
    /// The file questions its workers are waiting on, shared by every check of the session.
    pub(crate) in_flight: Arc<InFlight>,
    /// A project was opened with its files' stats left to the check ([`Then::saved_reads`]) and no
    /// check has taken that work yet: the next one does ([`check`], [`refresh`]).
    pub(crate) saved_reads: bool,
    /// The last background check could not finish (no worker thread, or it panicked): the
    /// missing list is not known to be complete until a scan fills it in ([`take_over_check`]).
    unchecked: bool,
}

impl MediaCheck {
    /// Whether checks run on a worker thread ([`Self::background`], on a host with threads).
    pub(crate) fn on_worker(&self) -> bool {
        self.background && !cfg!(target_arch = "wasm32")
    }
}

/// A check running on a worker thread.
struct Pending {
    /// [`Session::document_epoch`] when it began: its answers are about that document only.
    epoch: u64,
    worker: JoinHandle<Option<Answers>>,
    then: Then,
    /// Each stored path the worker takes a stat at for a proxy's record ([`ToAsk::looks`]) → the
    /// file the pool opened there and the latest read at the path ([`Seen::read`]) when the check
    /// began: a stat is applied only where both still stand.
    ///
    /// [`Seen::read`]: crate::media_watch::Seen::read
    looked_from: HashMap<String, (Option<String>, Option<FileRecord>)>,
    /// Stops the worker when the check is dropped (replaced, taken over or of another document).
    /// A worker inside a slow file call ends once that call returns: it asks nothing more.
    _stop: StopOnDrop,
}

impl Pending {
    /// Let go of the check, stopping its worker (detached; it asks nothing more). Returns the
    /// work it still had to do when it was a check of document `epoch`.
    fn retire(self, epoch: u64) -> Option<Then> {
        (self.epoch == epoch).then_some(self.then)
    }
}

/// Sets its flag when dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// What is left to do once a check has its answer (besides remembering the missing items).
#[derive(Default)]
struct Then {
    /// A project was opened or recovered: say what is missing and ask for it.
    opened: bool,
    /// Items missing before the check: each one that came back drops the slate the media pool
    /// cached for it, so the monitors show the file again.
    was_missing: BTreeSet<ItemId>,
    /// Files were imported: every item the media pool holds an offline record for when the check
    /// is applied counts as missing before it too (a view may have cached its slate before any
    /// check listed it, or while the check ran).
    imported: bool,
    /// A project was opened with its files' stats left to the check: what it saved of each file
    /// is kept as the last read of it where its path still reaches that file, its proxied files
    /// are read anew where their stats say so, as an open on the spot does
    /// ([`crate::commands::install_project`]), and the media pool reads the proxies it held meanwhile.
    saved_reads: bool,
}

impl Then {
    fn merge(&mut self, other: Then) {
        self.opened |= other.opened;
        self.imported |= other.imported;
        self.was_missing.extend(other.was_missing);
        self.saved_reads |= other.saved_reads;
    }
}

/// How a missing-media check asked for went.
pub(crate) enum Checked {
    /// Done on the spot: the list.
    Done(Vec<Missing>),
    /// Running on a worker thread; applied later ([`Session::poll_media_check`]).
    Running,
    /// Could not be started (no worker thread); the user was told.
    Failed,
}

impl Checked {
    pub(crate) fn list(&self) -> Option<&[Missing]> {
        match self {
            Checked::Done(list) => Some(list.as_slice()),
            Checked::Running | Checked::Failed => None,
        }
    }

    /// How many items miss a file (`missingMedia`; None while not done): a proxy out of date is
    /// no missing file, and one whose original is being read anew is out of date only until the
    /// read lands.
    pub(crate) fn missing_media(&self) -> Option<usize> {
        self.list().map(|list| list.iter().filter(|m| m.status != "proxyStale").count())
    }

    /// What results say in `missingMediaCheck` beside a `missingMedia` of `null` (None: done).
    pub(crate) fn note(&self) -> Option<&'static str> {
        match self {
            Checked::Done(_) => None,
            Checked::Running => Some("running"),
            Checked::Failed => Some("failed"),
        }
    }
}

/// Rescan and do `then`'s work, on the spot or ([`MediaCheck::background`]) on a worker thread.
fn check(s: &mut Session, mut then: Then) -> Checked {
    then.saved_reads |= std::mem::take(&mut s.media_check.saved_reads);
    if !s.media_check.on_worker() {
        let list = refresh(s);
        finish(s, &list, then, None);
        return Checked::Done(list);
    }
    // A check still running for this document is replaced, but what it still had to do is not
    // dropped: an open's question must survive the import that follows it.
    if let Some(old_then) = s.media_check.pending.take().and_then(|old| old.retire(s.document_epoch)) {
        then.merge(old_then);
    }
    if start(s, then) { Checked::Running } else { Checked::Failed }
}

/// Start a worker that checks the current project, `then` to be done once it is applied. False
/// (and the user told) when no worker thread could be started.
fn start(s: &mut Session, then: Then) -> bool {
    let stop = Arc::new(AtomicBool::new(false));
    let ask = ToAsk::of(&s.project, &s.media, &to_look(s, &then, may_come_back(s, &then)));
    let looked_from = ask.looks.iter().map(|(path, file)| (path.clone(), (file.clone(), latest_read(s, path)))).collect();
    let (services, in_flight, flag) = (s.services.clone(), s.media_check.in_flight.clone(), stop.clone());
    match std::thread::Builder::new().name("missing-media".into()).spawn(move || probe(&ask, &*services, &in_flight, &flag)) {
        Ok(worker) => {
            s.media_check.pending = Some(Pending { epoch: s.document_epoch, worker, then, looked_from, _stop: StopOnDrop(stop) });
            true
        }
        // never on this thread instead: it may be the interface's, and the share may be slow
        Err(e) => {
            s.media_check.saved_reads |= then.saved_reads;
            not_checked(s, &e.to_string());
            false
        }
    }
}

/// A background check that could not finish: the missing list stays as it was, and the user is
/// told, so nothing reads as "no media missing".
fn not_checked(s: &mut Session, why: &str) {
    s.media_check.unchecked = true;
    log::warn!("the missing-media check did not finish: {why}");
    s.error_toast("media.findMissing", "Media files could not be checked; File > Link Media… checks them again");
}

/// The latest read of the file at stored path `path` ([`crate::media_watch::Seen::read`]).
fn latest_read(s: &Session, path: &str) -> Option<FileRecord> {
    s.media_stamps.get(path).and_then(|seen| seen.read.clone())
}

/// The items `then` asks to have their slates dropped if they came back: those missing before the
/// check, and after an import every item the media pool holds an offline record for now.
fn may_come_back(s: &Session, then: &Then) -> BTreeSet<ItemId> {
    let mut items = then.was_missing.clone();
    if then.imported {
        items.extend(s.project.items.keys().copied().filter(|i| s.media.offline_status(*i).is_some()));
    }
    items
}

/// The stored paths whose stats `then`'s work needs once `back`'s items come back: their proxied
/// files' ([`proxied_path`]), and after an open that left its stats to the check, every file
/// media path with a saved record or a proxy ([`Then::saved_reads`]).
fn to_look(s: &Session, then: &Then, back: impl IntoIterator<Item = ItemId>) -> BTreeSet<String> {
    let p = &s.project;
    let mut paths: BTreeSet<String> = back.into_iter().filter_map(|i| proxied_path(p, i)).map(str::to_string).collect();
    if then.saved_reads {
        paths.extend(p.items.values().filter_map(|it| {
            let m = it.as_media()?;
            let MediaRef::File { path } = &m.media else { return None };
            (m.last_read.is_some() || proxied_path(p, it.id).is_some()).then(|| path.clone())
        }));
    }
    paths
}

/// Of [`may_come_back`], the items `list` does not list missing or offline.
fn coming_back(s: &Session, list: &[Missing], then: &Then) -> Vec<ItemId> {
    let gone: BTreeSet<ItemId> = list.iter().filter(|m| matches!(m.status, "missing" | "offline")).map(|m| ItemId(m.item)).collect();
    may_come_back(s, then).into_iter().filter(|i| !gone.contains(i)).collect()
}

/// The work a check leaves after [`remember`]ing its list, with the stats its worker took
/// (`looks`; None: none, so they are taken here). Items that came back are worked out now, not
/// when the check began: their sources (and cached slates) are dropped, and the view is refreshed
/// ([`Session::bump_view`]) so no frame cached under the current revision shows the slate.
fn finish(s: &mut Session, list: &[Missing], then: Then, looks: Option<&Looks>) {
    if then.opened {
        say_missing(s, list);
    }
    let back = coming_back(s, list, &then);
    for item in &back {
        s.media.remove(*item);
    }
    let pool = s.media.clone();
    let looked = |path: &str| match looks {
        Some(looks) => looks.get(path).cloned().flatten(),
        None => pool.follow(path).ok().and_then(|file| look(&file)),
    };
    let mut reread = back.clone();
    if then.saved_reads {
        reread = s.project.items.keys().copied().collect();
        s.note_saved_reads_looked(&reread, &looked);
    }
    if !reread.is_empty() {
        s.read_anew_looked(&reread, &looked);
    }
    if then.saved_reads {
        s.media.release_proxies();
    }
    if !back.is_empty() || then.saved_reads {
        s.bump_view();
    }
}

impl Session {
    /// Apply a finished background missing-media check ([`MediaCheck::background`]); does nothing
    /// while it runs. Never touches the file system: the project as it is now is classified with
    /// the worker's answers. When it needs an answer the worker does not have (a path the project
    /// gained since, or a proxy the worker had no reason to ask about), nothing is applied and a
    /// new check of the current project starts, carrying the work still to do. A check of a
    /// document that has since been replaced is dropped; one whose worker panicked is dropped and
    /// the user told.
    pub fn poll_media_check(&mut self) {
        // a check of another document is dropped before its worker is looked at: a stalled one
        // is stopped and detached, and nothing keeps polling for it
        if self.media_check.pending.as_ref().is_some_and(|p| p.epoch != self.document_epoch) {
            self.media_check.pending = None;
            return;
        }
        if !self.media_check.pending.as_ref().is_some_and(|p| p.worker.is_finished()) {
            return;
        }
        let Some(Pending { worker, then, looked_from, .. }) = self.media_check.pending.take() else { return };
        // `Err` is a panic on the worker; `None` a stop, which a pending check never gets
        let Ok(Some(answers)) = worker.join() else {
            self.media_check.saved_reads |= then.saved_reads;
            not_checked(self, "the worker thread stopped");
            return;
        };
        let mut unknown = false;
        let list = scan_items(self.project.items.values(), |path| {
            answers.probes.get(path).copied().unwrap_or_else(|| {
                unknown = true;
                true
            })
        });
        // a stat the check's work needs that the worker did not take (it came to be needed after
        // the check began: an item coming back with a proxy, a path an opened project gained)
        unknown |= to_look(self, &then, coming_back(self, &list, &then)).iter().any(|path| !answers.looks.contains_key(path));
        // A stat the worker took is applied only to what it was taken of. Where the pool now opens
        // another file at the path, it is of the wrong file: the check runs again. Where the path
        // has a newer read (the media watcher's, an import's, a link's), that read stands: the stat
        // may have been taken before it, and would replace it with an older, unidentified record.
        let mut looks = answers.looks;
        for (path, seen) in &mut looks {
            let Some((file, read)) = looked_from.get(path) else { continue };
            if self.media.follow(path).ok() != *file {
                unknown = true;
            } else if latest_read(self, path) != *read {
                *seen = None;
            }
        }
        if unknown {
            start(self, then);
            return;
        }
        remember(self, &list);
        finish(self, &list, then, Some(&looks));
    }

    /// Whether a background missing-media check is still to be applied ([`Session::poll_media_check`]).
    pub fn media_check_running(&self) -> bool {
        self.media_check.pending.as_ref().is_some_and(|p| p.epoch == self.document_epoch)
    }
}

/// After an import: rescan, and drop the slate of every item that came back (listed missing, or
/// with an offline record in the media pool when the check is applied).
pub(crate) fn refresh_imported(s: &mut Session) -> Checked {
    let was_missing: BTreeSet<ItemId> = s.offline.missing.iter().copied().collect();
    check(s, Then { was_missing, imported: true, ..Then::default() })
}

/// Rescan after a change that may have made items missing or brought them back (in the
/// background when [`MediaCheck::background`] is on).
pub(crate) fn refresh_soon(s: &mut Session) {
    check(s, Then::default());
}

/// Which properties must match (Link Media ▸ Match File Properties) and how to relink.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MatchOptions {
    pub file_name: bool,
    pub extension: bool,
    /// The content fingerprint recorded at import ("Clip ID"). Items without one skip this.
    pub clip_id: bool,
    pub duration: bool,
    /// Media start timecode.
    pub media_start: bool,
    /// Frame size, frame rate and audio channel count.
    pub metadata: bool,
    /// Keep clips on the same timecode when the new file's start timecode differs.
    pub align_timecode: bool,
    /// After one file is found, apply its folder remap to the other missing files.
    pub relink_others: bool,
}

impl Default for MatchOptions {
    fn default() -> Self {
        Self { file_name: true, extension: true, clip_id: true, duration: true, media_start: false, metadata: true, align_timecode: false, relink_others: true }
    }
}

impl MatchOptions {
    pub fn from_params(p: &Value) -> Self {
        let mut o: MatchOptions = p.get("match").and_then(|m| serde_json::from_value(m.clone()).ok()).unwrap_or_default();
        if let Some(b) = bool_p(p, "relinkOthers") {
            o.relink_others = b;
        }
        if let Some(b) = bool_p(p, "alignTimecode") {
            o.align_timecode = b;
        }
        o
    }
}

#[cfg(test)]
thread_local! {
    /// A change of the file a relink's candidate was opened from, run between its open and the
    /// link ([`relink`]).
    pub(crate) static CANDIDATE_OPENED: crate::media_pool::SeamCode = crate::media_pool::SeamCode::new(None);
}

/// The result of checking one candidate file against a clip.
#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub path: String,
    /// Passes every enabled check.
    pub ok: bool,
    /// The fingerprint matched the one recorded at import (None = nothing recorded / not read).
    pub identity_match: Option<bool>,
    pub problems: Vec<String>,
    /// Ranking: identity match first, then name, extension, duration.
    pub score: u32,
    #[serde(skip)]
    pub info: Option<MediaInfo>,
    /// The file as the check read it: where it was, its stamp and its identity, from the one open
    /// [`Self::source`] reads (`MediaPool::open_input`). Linking records it as the item's record of
    /// its original, so the record is of the candidate that passed the checks, whatever its path
    /// names by the time the link is made.
    #[serde(skip)]
    pub record: Option<FileRecord>,
    #[serde(skip)]
    pub source: Option<filmcraft_media::SharedSource>,
}

impl Candidate {
    /// The candidate's identity, as its check read it.
    pub fn identity(&self) -> Option<MediaIdentity> {
        self.record.as_ref().and_then(|r| r.identity)
    }
}

/// Check `path` as the new file of media item `item`. Opening the file (needed for duration,
/// timecode and metadata) is skipped when a cheap check already failed.
pub fn check_candidate(s: &Session, item: ItemId, path: &str, o: &MatchOptions) -> Result<Candidate> {
    let it = s.project.item(item).ok_or_else(|| bad("media.relink", format!("no item {}", item.0)))?;
    let m = it.as_media().ok_or_else(|| bad("media.relink", format!("item {} is not media", item.0)))?;
    let old = match &m.media {
        MediaRef::File { path } => path.clone(),
        MediaRef::Generator(_) => return Err(bad("media.relink", "generated media has no file to link")),
    };
    let mut c = Candidate { path: path.to_string(), ..Default::default() };
    let (on, oe) = split_ext(file_name(&old));
    let (nn, ne) = split_ext(file_name(path));
    let name_ok = on.eq_ignore_ascii_case(nn);
    let ext_ok = oe.eq_ignore_ascii_case(ne);
    if o.file_name && !name_ok {
        c.problems.push(format!("file name differs ({nn} vs {on})"));
    }
    if o.extension && !ext_ok {
        c.problems.push(format!("extension differs (.{ne} vs .{oe})"));
    }
    // one open of the file gives its identity for the check, its record and, past the checks, the
    // source the item reads
    let read = crate::media_pool::Input::open(path, &*s.services).and_then(|input| Ok((input.record(crate::media_pool::Identify::Required)?, input)));
    let input = match read {
        Ok((record, input)) => {
            if let (Some(want), Some(id)) = (m.identity, record.identity) {
                let same = want == id;
                c.identity_match = Some(same);
                if o.clip_id && !same {
                    c.problems.push(if want.size != id.size {
                        format!("not the same file: {} bytes, the original had {}", id.size, want.size)
                    } else {
                        "not the same file: the content fingerprint differs".to_string()
                    });
                }
            }
            c.record = Some(record);
            input
        }
        Err(e) => {
            c.problems.push(format!("can't read {path}: {e}"));
            return Ok(c);
        }
    };
    if c.problems.is_empty() {
        match s.media.open_input(path, input) {
            Ok(src) => {
                let info = src.info().clone();
                let fd = m.info.frame_rate().frame_duration();
                if o.duration && m.info.duration > Tick::ZERO && (info.duration - m.info.duration).0.abs() > fd.0 {
                    c.problems.push(format!("duration differs ({:.3}s vs {:.3}s)", info.duration.seconds(), m.info.duration.seconds()));
                }
                if o.media_start && info.start_timecode != m.info.start_timecode {
                    c.problems.push(format!("media start differs ({:?} vs {:?})", info.start_timecode, m.info.start_timecode));
                }
                if o.metadata {
                    if let (Some(a), Some(b)) = (&info.video, &m.info.video)
                        && ((a.width, a.height) != (b.width, b.height) || a.frame_rate != b.frame_rate)
                    {
                        c.problems.push(format!(
                            "video differs ({}×{} {} vs {}×{} {})",
                            a.width,
                            a.height,
                            a.frame_rate.label(),
                            b.width,
                            b.height,
                            b.frame_rate.label()
                        ));
                    }
                    if info.video.is_some() != m.info.video.is_some() {
                        c.problems.push("video stream presence differs".into());
                    }
                    if let (Some(a), Some(b)) = (info.audio(), m.info.audio())
                        && a.channels != b.channels
                    {
                        c.problems.push(format!("audio channels differ ({} vs {})", a.channels, b.channels));
                    }
                }
                c.info = Some(info);
                c.source = Some(src);
            }
            Err(e) => c.problems.push(format!("can't open {path}: {e}")),
        }
    }
    c.ok = c.problems.is_empty();
    c.score = u32::from(c.identity_match == Some(true)) * 8 + u32::from(name_ok) * 4 + u32::from(ext_ok) * 2 + u32::from(c.ok);
    Ok(c)
}

/// The folder remap implied by a file moving from `old` to `new`: the longest common trailing
/// path components are dropped, the rest is (old prefix, new prefix). Separators are normalised
/// to `/` for matching, so a Windows path can be remapped to a macOS one.
pub fn derive_remap(old: &str, new: &str) -> Option<(String, String)> {
    let norm = |p: &str| p.replace('\\', "/");
    let (o, n) = (norm(old), norm(new));
    let oc: Vec<&str> = o.split('/').collect();
    let nc: Vec<&str> = n.split('/').collect();
    let mut k = 0;
    while k < oc.len().min(nc.len()) && oc[oc.len() - 1 - k] == nc[nc.len() - 1 - k] {
        k += 1;
    }
    if k == 0 {
        return None;
    }
    let op = oc[..oc.len() - k].join("/");
    let np = nc[..nc.len() - k].join("/");
    (op != np).then_some((op, np))
}

/// Apply a remap to a path (None when it doesn't start with the old prefix).
pub fn apply_remap(path: &str, from: &str, to: &str) -> Option<String> {
    let p = path.replace('\\', "/");
    let from = from.replace('\\', "/");
    let to = to.replace('\\', "/");
    let rest = p.strip_prefix(from.trim_end_matches('/'))?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    Some(format!("{}{rest}", to.trim_end_matches('/')))
}

/// One planned relink: item → (new path, checked candidate).
struct Plan {
    item: ItemId,
    cand: Candidate,
}

fn script_users(s: &Session, media: ItemId) -> Vec<ItemId> {
    s.project.items.keys().copied().filter(|source| s.project.resolve_media(*source).is_some_and(|(root, _, _)| root == media)).collect()
}

fn needs_script_review(s: &Session, media: ItemId, identity: Option<MediaIdentity>) -> bool {
    let users = script_users(s, media);
    s.project.items.values().filter_map(|item| item.as_script()).any(|doc| doc.unverified_marked_takes(&users, identity) > 0)
}

/// Apply planned relinks as one undo step.
fn apply(s: &mut Session, plans: Vec<Plan>, align_timecode: bool, confirmed_item: Option<ItemId>, label: &str) -> Result<Vec<Value>> {
    // A Script take, like a sequence clip, refers to a Project item. Resolve all subclips
    // before changing any media so both direct and nested references are checked together.
    let script_sources: Vec<_> = plans.iter().map(|plan| (script_users(s, plan.item), plan.cand.identity())).collect();
    if plans.iter().zip(&script_sources).any(|(plan, (sources, identity))| {
        Some(plan.item) != confirmed_item
            && s.project.items.values().filter_map(|item| item.as_script()).any(|doc| doc.unverified_marked_takes(sources, *identity) > 0)
    }) {
        return Err(bad(
            "media.relink",
            format!(
                "{SCRIPT_MARKS_RELINK_REVIEW}: the file is not identity-confirmed as the same footage; retry with `confirmScriptSameFootage:true` only after review, or rebind the Script take"
            ),
        ));
    }
    let rows: Vec<Value> = plans.iter().map(|p| json!({"item": p.item.0, "path": p.cand.path})).collect();
    let sources: Vec<(ItemId, String, filmcraft_media::SharedSource)> =
        plans.iter().filter_map(|p| p.cand.source.clone().map(|src| (p.item, p.cand.path.clone(), src))).collect();
    s.edit(label, |proj, _| {
        for (p, (users, identity)) in plans.iter().zip(&script_sources) {
            let Some(m) = proj.item_mut(p.item).and_then(|i| i.as_media_mut()) else { continue };
            let old_tc = m.info.start_timecode;
            let rate = m.info.frame_rate();
            m.media = MediaRef::File { path: p.cand.path.clone() };
            m.offline = false;
            if let Some(record) = &p.cand.record {
                // The proxy is made from the new file if the records prove it was made from the
                // file this link read, by identity and by stamp: its record then moves to that
                // file, so a later change of the file shows by its stamp. Otherwise it keeps what
                // it was made from, and is current again only on a file that record describes.
                if let Some(origin) = m.proxy_made_from.as_mut()
                    && origin.describes(record)
                {
                    *origin = record.clone();
                }
                if record.identity.is_some() {
                    m.identity = record.identity;
                }
                m.last_read = Some(record.clone());
            }
            let mut shift = Tick::ZERO;
            if let Some(info) = &p.cand.info {
                let new_tc = info.start_timecode;
                if align_timecode && let (Some(a), Some(b)) = (old_tc, new_tc) {
                    // what was at old timecode a + t sits at new media time t + (a - b), each
                    // timecode in its own file's frames (an EDL item's are at the list's rate)
                    shift = info.frame_rate().tick_of(b) - rate.tick_of(a);
                }
                m.info = info.clone();
            }
            proj.shift_media_time(p.item, shift);
            for item in proj.items.values_mut() {
                if let ItemKind::Script(doc) = &mut item.kind
                    && doc.slates.iter().flat_map(|slate| &slate.takes).any(|take| take.source.is_some_and(|source| users.contains(&source)))
                {
                    std::sync::Arc::make_mut(doc).relink_sources(users, *identity);
                }
            }
            if p.cand.info.is_some() {
                // The item's size is now the file's own. Clips that came from an interchange import
                // while the file was missing still have an "auto" (NaN) anchor waiting for it:
                // centre it in the real picture. Points that are numbers are not touched.
                proj.resolve_placed_auto_points(|_| true, |source| source.id == p.item);
            }
        }
        Ok(())
    })?;
    for p in &plans {
        s.media.allow(&p.cand.path);
    }
    s.note_reads(&plans.iter().map(|p| p.item).collect::<Vec<_>>());
    for (item, path, src) in sources {
        let raw = s.project.item(item).and_then(|it| it.as_media()).and_then(|clip| clip.interpret.raw);
        s.media.insert_reopened_file(item, &path, src, raw);
    }
    let gone: Vec<ItemId> = plans.iter().map(|p| p.item).collect();
    s.offline.missing.retain(|i| !gone.contains(i));
    if s.offline.missing.is_empty() {
        s.offline.prompt = false;
    }
    Ok(rows)
}

/// Other missing items that the remap (or the new file's folder) finds, checked.
fn others(s: &Session, skip: ItemId, old: &str, new: &str, o: &MatchOptions) -> Vec<Plan> {
    let remap = derive_remap(old, new);
    let new_dir = Path::new(new).parent().map(Path::to_path_buf);
    let mut out = Vec::new();
    for m in scan(&s.project, &s.media, &*s.services) {
        let id = ItemId(m.item);
        if id == skip || m.status != "missing" {
            continue;
        }
        let mut tries = Vec::new();
        if let Some((f, t)) = &remap
            && let Some(p) = apply_remap(&m.path, f, t)
        {
            tries.push(p);
        }
        if let Some(d) = &new_dir {
            tries.push(d.join(&m.file_name).to_string_lossy().into_owned());
        }
        for p in tries {
            if s.services.file_size(&p).is_err() {
                continue;
            }
            if let Ok(c) = check_candidate(s, id, &p, o)
                && c.ok
            {
                out.push(Plan { item: id, cand: c });
                break;
            }
        }
    }
    out
}

/// `media.relink`: link `item` to `path` (checked unless `force`), then the others.
pub fn relink(s: &mut Session, p: &Value) -> Result<Value> {
    take_over_check(s);
    let item = u64_p(p, "item").map(ItemId).ok_or_else(|| bad("media.relink", "need `item`"))?;
    let path = str_p(p, "path").ok_or_else(|| bad("media.relink", "need `path`"))?.to_string();
    let force = bool_p(p, "force").unwrap_or(false);
    let o = MatchOptions::from_params(p);
    let old = match s.project.item(item).and_then(|i| i.as_media()).map(|m| m.media.clone()) {
        Some(MediaRef::File { path }) => path,
        _ => return Err(bad("media.relink", format!("item {} is not file media", item.0))),
    };
    let mut c = check_candidate(s, item, &path, &o)?;
    if !c.ok && !force {
        return Err(EngineError::Other(format!("{} doesn't match {}: {}", file_name(&path), file_name(&old), c.problems.join("; "))));
    }
    if c.source.is_none() {
        // Forced past a failed check: the file was never opened for its properties, so do it now
        // and let the item take the new file's own info instead of keeping the old file's, and
        // what that open read as its record.
        let Ok((src, record)) = s.media.open_file_recorded(&path, &*s.services, crate::media_pool::Identify::IfReadable) else {
            return Err(EngineError::Other(format!("{path} can't be opened")));
        };
        c.info = Some(src.info().clone());
        c.source = Some(src);
        c.record = Some(record);
    }
    #[cfg(test)]
    crate::media_pool::run_seam(&CANDIDATE_OPENED);
    let mut plans = vec![Plan { item, cand: c }];
    let mut needs_review = Vec::new();
    if o.relink_others {
        for plan in others(s, item, &old, &path, &o) {
            if needs_script_review(s, plan.item, plan.cand.identity()) {
                needs_review.push(json!({"item": plan.item.0, "path": plan.cand.path, "reason": SCRIPT_MARKS_RELINK_REVIEW}));
            } else {
                plans.push(plan);
            }
        }
    }
    let confirmed_item = bool_p(p, "confirmScriptSameFootage").unwrap_or(false).then_some(item);
    let rows = apply(s, plans, o.align_timecode, confirmed_item, "Link Media")?;
    Ok(json!({"relinked": rows, "needsReview": needs_review, "remaining": s.offline.missing.iter().map(|i| i.0).collect::<Vec<_>>()}))
}

/// `media.autoRelink`: `{from, to}` remaps a folder prefix; `{folder}` searches a folder tree.
pub fn auto_relink(s: &mut Session, p: &Value) -> Result<Value> {
    take_over_check(s);
    let o = MatchOptions::from_params(p);
    let missing: Vec<Missing> = scan(&s.project, &s.media, &*s.services).into_iter().filter(|m| m.status == "missing").collect();
    let mut plans = Vec::new();
    let mut failed = Vec::new();
    if let (Some(from), Some(to)) = (str_p(p, "from"), str_p(p, "to")) {
        for m in &missing {
            let Some(np) = apply_remap(&m.path, from, to) else { continue };
            match check_candidate(s, ItemId(m.item), &np, &o) {
                Ok(c) if c.ok => plans.push(Plan { item: ItemId(m.item), cand: c }),
                Ok(c) => failed.push(json!({"item": m.item, "path": np, "problems": c.problems})),
                Err(e) => failed.push(json!({"item": m.item, "path": np, "problems": [e.to_string()]})),
            }
        }
    } else if let Some(folder) = str_p(p, "folder") {
        let index = index_folder(Path::new(folder), 20_000);
        for m in &missing {
            let key = m.file_name.to_ascii_lowercase();
            let mut best: Option<Candidate> = None;
            for cand in index.get(&key).into_iter().flatten() {
                if let Ok(c) = check_candidate(s, ItemId(m.item), &cand.to_string_lossy(), &o)
                    && c.ok
                    && best.as_ref().is_none_or(|b| c.score > b.score)
                {
                    best = Some(c);
                }
            }
            match best {
                Some(c) => plans.push(Plan { item: ItemId(m.item), cand: c }),
                None => failed.push(json!({"item": m.item, "path": m.path, "problems": ["no matching file found"]})),
            }
        }
    } else {
        return Err(bad("media.autoRelink", "need `from` and `to`, or `folder`"));
    }
    let mut needs_review = Vec::new();
    plans.retain(|plan| {
        if needs_script_review(s, plan.item, plan.cand.identity()) {
            needs_review.push(json!({"item": plan.item.0, "path": plan.cand.path, "reason": SCRIPT_MARKS_RELINK_REVIEW}));
            false
        } else {
            true
        }
    });
    let rows = if plans.is_empty() { Vec::new() } else { apply(s, plans, o.align_timecode, None, "Link Media")? };
    refresh(s);
    Ok(json!({"relinked": rows, "failed": failed, "needsReview": needs_review, "remaining": s.offline.missing.iter().map(|i| i.0).collect::<Vec<_>>()}))
}

/// Files under `root` by lower-case file name (breadth-first, at most `limit` files).
pub fn index_folder(root: &Path, limit: usize) -> BTreeMap<String, Vec<PathBuf>> {
    let mut out: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut queue = std::collections::VecDeque::from([root.to_path_buf()]);
    let mut n = 0;
    while let Some(d) = queue.pop_front() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = e.file_type() else { continue };
            // A relink search must stay within the folder explicitly chosen by the user. In
            // particular, following a directory symlink can make a small loop defeat the file
            // budget and walk an unrelated tree. Symlinked files are still candidates.
            let is_file = if file_type.is_symlink() { std::fs::metadata(&p).is_ok_and(|m| m.is_file()) } else { file_type.is_file() };
            if file_type.is_dir() {
                queue.push_back(p);
            } else if is_file {
                out.entry(name.to_ascii_lowercase()).or_default().push(p);
                n += 1;
                if n >= limit {
                    return out;
                }
            }
        }
    }
    out
}

/// `media.search {folder, item?, exactName?}`: candidate files for one missing item (or all).
pub fn search(s: &Session, p: &Value) -> Result<Value> {
    let folder = str_p(p, "folder").ok_or_else(|| bad("media.search", "need `folder`"))?;
    let exact = bool_p(p, "exactName").unwrap_or(true);
    let o = MatchOptions::from_params(p);
    let items: Vec<ItemId> = match u64_p(p, "item") {
        Some(i) => vec![ItemId(i)],
        None => scan(&s.project, &s.media, &*s.services).into_iter().filter(|m| m.status == "missing").map(|m| ItemId(m.item)).collect(),
    };
    let index = index_folder(Path::new(folder), 20_000);
    let mut out = Vec::new();
    for id in items {
        let Some(MediaRef::File { path }) = s.project.item(id).and_then(|i| i.as_media()).map(|m| m.media.clone()) else { continue };
        let fname = file_name(&path).to_ascii_lowercase();
        let stem = split_ext(&fname).0.to_string();
        let mut cands: Vec<Candidate> = Vec::new();
        for (name, paths) in &index {
            let hit = if exact { *name == fname } else { split_ext(name).0 == stem || name.contains(&stem) };
            if !hit {
                continue;
            }
            for f in paths {
                if let Ok(mut c) = check_candidate(s, id, &f.to_string_lossy(), &o) {
                    // results are listed, not played: holding every candidate's decoder (and a
                    // decoded still for each alias of one image) kept them all in memory;
                    // relinking reopens the chosen file
                    c.source = None;
                    cands.push(c);
                }
            }
        }
        cands.sort_by(|a, b| b.score.cmp(&a.score).then(a.path.cmp(&b.path)));
        out.push(json!({"item": id.0, "candidates": cands}));
    }
    Ok(json!({"results": out}))
}

/// Whether Make Offline ▸ delete may remove `path` for item `id`: a regular file (not a link or
/// a folder) with a media extension, whose size and fingerprint equal the ones recorded when the
/// item was imported or linked. An item with no recorded identity (a New Offline File placeholder,
/// or a project from an older build) has no evidence it was ever linked to this file, so it goes
/// offline and its file is left alone; relinking it records an identity.
fn deletable_media(s: &Session, id: ItemId, path: &str) -> bool {
    let p = Path::new(path);
    if !filmcraft_media::is_importable(p) || !std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let recorded = s.project.item(id).and_then(|i| i.as_media()).and_then(|m| m.identity);
    recorded.is_some_and(|want| identity_of(&*s.services, path).is_ok_and(|have| have == want))
}

/// `media.makeOffline {items?, deleteFiles?}`.
pub fn make_offline(s: &mut Session, p: &Value) -> Result<Value> {
    let items: Vec<ItemId> = match p.get("items").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(Value::as_u64).map(ItemId).collect(),
        None => u64_p(p, "item").map(|i| vec![ItemId(i)]).unwrap_or_else(|| s.state.project_selection.clone()),
    };
    let files: Vec<(ItemId, String)> = items
        .iter()
        .filter_map(|i| match s.project.item(*i).and_then(|it| it.as_media()).map(|m| &m.media) {
            Some(MediaRef::File { path }) => Some((*i, path.clone())),
            _ => None,
        })
        .collect();
    if files.is_empty() {
        return Err(bad("media.makeOffline", "select file-based media items"));
    }
    let delete = bool_p(p, "deleteFiles").unwrap_or(false);
    let ids: Vec<ItemId> = files.iter().map(|(i, _)| *i).collect();
    mark_offline(s, "Make Offline", &ids)?;
    let mut deleted = Vec::new();
    if delete {
        for (id, path) in &files {
            // Stored paths in an opened document are not authority to delete arbitrary files.
            // Delete only the resolved path that the media pool permits opening, and only when
            // it is a regular media file that is still the one the item was linked to.
            if let Ok(path) = s.media.follow(path)
                && deletable_media(s, *id, &path)
                && std::fs::remove_file(&path).is_ok()
            {
                deleted.push(path.clone());
            }
        }
    }
    refresh(s);
    Ok(json!({"offline": ids.iter().map(|i| i.0).collect::<Vec<_>>(), "deleted": deleted}))
}

/// Make the media `items` offline on purpose, as one undo step labelled `label`. Like every move
/// of the flag, this lets go of what the pool holds for each item at once
/// ([`crate::MediaPool::let_go`]), whether or not a view ever shows the slate: the file, which may
/// change unseen while its media is offline, is not held open for it meanwhile. The item's
/// offline record is written with the flag, so a job queued from an older snapshot cannot take
/// the item's word on itself away from it.
fn mark_offline(s: &mut Session, label: &str, items: &[ItemId]) -> Result<()> {
    s.edit(label, |proj, _| {
        for i in items {
            if let Some(m) = proj.item_mut(*i).and_then(|it| it.as_media_mut()) {
                m.offline = true;
            }
        }
        Ok(())
    })?;
    for i in items {
        s.media.let_go(*i, MediaPool::made_offline_status(&s.project, *i).map_or(OfflineChange::Clear, OfflineChange::Set));
    }
    Ok(())
}

fn status_json(s: &Session, id: ItemId) -> Option<Value> {
    let it = s.project.item(id)?;
    let m = it.as_media()?;
    let path = match &m.media {
        MediaRef::File { path } => Some(path.clone()),
        MediaRef::Generator(_) => None,
    };
    let status = match &path {
        None => "generated",
        Some(_) if m.offline => "offline",
        Some(p) if !file_exists(&s.media, &*s.services, p) => "missing",
        Some(_) => match s.media.offline_status(id) {
            Some(o) if o.reason == filmcraft_render::offline::OfflineReason::Unreadable => "unreadable",
            _ => "online",
        },
    };
    let proxy = match &m.proxy {
        Some(MediaRef::File { path }) => json!({
            "path": path,
            "online": file_exists(&s.media, &*s.services, path),
            "stale": m.proxy_is_stale(),
        }),
        _ => Value::Null,
    };
    Some(json!({
        "item": id.0,
        "name": it.name,
        "path": path,
        "status": status,
        "identity": m.identity,
        "proxy": proxy,
    }))
}

pub fn commands() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: "media.findMissing",
            label: "Find Missing Media",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            run: |s, _| {
                let list = refresh(s);
                Ok(json!({"missing": list}))
            },
            journal: false,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.status",
            label: "Media Status",
            menu: &[],
            shortcut: None,
            params: r#"{"item":id?}"#,
            enabled: always,
            run: |s, p| {
                let ids: Vec<ItemId> = match u64_p(p, "item") {
                    Some(i) => vec![ItemId(i)],
                    None => s.project.items.values().filter(|i| i.as_media().is_some()).map(|i| i.id).collect(),
                };
                Ok(Value::Array(ids.into_iter().filter_map(|i| status_json(s, i)).collect()))
            },
            journal: false,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.linkMedia",
            label: "Link Media…",
            menu: &["File"],
            shortcut: None,
            params: r#"{}  (opens the Link Media dialog; agents use media.relink / media.autoRelink)"#,
            enabled: always,
            run: |s, _| {
                let list = refresh(s);
                s.offline.prompt = !list.is_empty();
                Ok(json!({"missing": list}))
            },
            journal: false,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.relink",
            label: "Relink Media",
            menu: &[],
            shortcut: None,
            params: r#"{"item":id,"path":str,"force":bool=false,"confirmScriptSameFootage":bool=false,"relinkOthers":bool=true,"alignTimecode":bool=false,"match":{"fileName":bool,"extension":bool,"clipId":bool,"duration":bool,"mediaStart":bool,"metadata":bool}?}"#,
            enabled: always,
            run: relink,
            journal: true,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.refreshChanged",
            label: "Refresh Changed Media",
            menu: &[],
            shortcut: None,
            params: "{}",
            enabled: always,
            run: crate::media_watch::refresh_changed,
            journal: true,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.replaceFootage",
            label: "Replace Footage…",
            menu: &[],
            shortcut: None,
            params: r#"{"item":id,"path":str}"#,
            enabled: always,
            run: |s, p| {
                let mut q = p.clone();
                q["force"] = json!(true);
                q["relinkOthers"] = json!(false);
                relink(s, &q)
            },
            journal: true,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.autoRelink",
            label: "Relink Moved Media",
            menu: &[],
            shortcut: None,
            params: r#"{"from":str,"to":str}|{"folder":str} + match options"#,
            enabled: always,
            run: auto_relink,
            journal: true,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.search",
            label: "Search for Media",
            menu: &[],
            shortcut: None,
            params: r#"{"folder":str,"item":id?,"exactName":bool=true}"#,
            enabled: always,
            run: |s, p| search(s, p),
            journal: false,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.makeOffline",
            label: "Make Offline…",
            menu: &["File"],
            shortcut: None,
            params: r#"{"items":[id]?,"deleteFiles":bool=false}"#,
            enabled: |s| {
                let any = s
                    .state
                    .project_selection
                    .iter()
                    .any(|i| s.project.item(*i).and_then(|x| x.as_media()).is_some_and(|m| matches!(m.media, MediaRef::File { .. })));
                if any { Ok(()) } else { Err("select file-based media in the Project panel".into()) }
            },
            run: make_offline,
            journal: true,
            named: crate::commands::NamedKeys::NONE,
        },
        CommandSpec {
            id: "media.offlineAll",
            label: "Offline All",
            menu: &[],
            shortcut: None,
            params: "{}  (mark every missing file offline, saved with the project, and close the Link Media dialog)",
            enabled: always,
            run: offline_all,
            journal: true,
            named: crate::commands::NamedKeys::NONE,
        },
    ]
}

/// `media.offlineAll`: mark every missing item offline on purpose, so the project remembers the
/// choice and reopening it does not ask again (as in Premiere). Relinking clears the mark.
fn offline_all(s: &mut Session, _: &Value) -> Result<Value> {
    take_over_check(s);
    let ids: Vec<ItemId> = s.offline.missing.iter().copied().filter(|i| s.project.item(*i).and_then(|it| it.as_media()).is_some_and(|m| !m.offline)).collect();
    if !ids.is_empty() {
        mark_offline(s, "Offline All", &ids)?;
    }
    s.offline.prompt = false;
    Ok(json!({"offline": s.offline.missing.iter().map(|i| i.0).collect::<Vec<_>>()}))
}

/// After a project opens: find missing files and ask for them. [`Checked::missing_media`] is the
/// result's `missingMedia`.
pub(crate) fn on_open(s: &mut Session) -> Checked {
    check(s, Then { opened: true, ..Then::default() })
}

/// Tell the user about the missing media of a project just opened, and ask for it.
fn say_missing(s: &mut Session, list: &[Missing]) {
    let refused: Vec<String> =
        list.iter().filter(|m| m.status == "missing").filter_map(|m| s.media.follow(&m.path).err().map(|why| format!("{} ({why})", m.path))).collect();
    if !refused.is_empty() {
        log::warn!("media paths stored in the project not opened: {}", refused.join(", "));
        s.toast(format!("Not opening {} media file(s) the project names on another computer or device; File > Link Media… reconnects them", refused.len()));
    }
    // Items made offline on purpose (Make Offline / Offline All) don't ask again.
    let missing = list.iter().filter(|m| m.status == "missing").count();
    s.offline.prompt = missing > 0;
    if missing > 0 {
        s.toast(format!("{missing} media file(s) are missing; File > Link Media… reconnects them"));
    }
}
