//! The sending half: import a path into a blob store, serve it, hand out a
//! ticket, and stop once the other side has it all.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use futures_buffered::BufferedStreamExt;
use indicatif::{HumanBytes, MultiProgress, ProgressBar};
use iroh::protocol::Router;
use iroh_blobs::{
    BlobFormat, BlobsProtocol,
    api::{
        Store, TempTag,
        blobs::{AddPathOptions, AddProgressItem, ImportMode},
    },
    format::collection::Collection,
    protocol::ChunkRangesSeq,
    provider::events::{
        ConnectMode, EventMask, EventSender, ProviderMessage, RequestMode, RequestUpdate,
    },
    store::fs::FsStore,
    ticket::BlobTicket,
};
use n0_future::{FuturesUnordered, StreamExt, task::AbortOnDropHandle};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tracing::debug;
use walkdir::WalkDir;

use crate::{CommonArgs, SendArgs, progress, relay, signals, store};

/// Index 0 of a get request is the hash sequence itself and index 1 the
/// collection metadata; the files start at 2.
const FIRST_PAYLOAD_INDEX: u64 = 2;

#[derive(Debug, Error)]
pub enum ImportError {
    #[error("{name} could not be imported")]
    Failed {
        name: String,
        #[source]
        source: std::io::Error,
    },
    #[error("the import of {name} ended without producing a tag")]
    NoTag { name: String },
    #[error("{0} contains no regular files")]
    Empty(PathBuf),
    #[error("file names must be valid utf-8, and {0} is not")]
    NotUtf8(PathBuf),
}

/// How long any one step of shutting down may take. The signal handler stays
/// installed after the first ctrl-c, so a second one does nothing: a step that
/// hangs has to give up by itself.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// How often the sender looks at the files it is offering.
const SOURCE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// How the wait for a receiver ended.
enum Outcome {
    Sent(Transfer),
    Stopped,
    /// A file changed or went away under us; the name is the collection's.
    SourceChanged(String),
}

/// What a finished transfer tells us, for the summary line.
#[derive(Debug)]
struct Transfer {
    peer: String,
    bytes: u64,
    elapsed: Duration,
}

pub async fn run(args: SendArgs, common: &CommonArgs) -> Result<()> {
    // Listening before there is anything to clean up, so that at no point does
    // a signal kill us with the scratch store still on disk.
    let interrupted = signals::interrupted();
    tokio::pin!(interrupted);

    let path = args
        .path
        .canonicalize()
        .with_context(|| format!("cannot read {}", args.path.display()))?;
    // Names in the collection are relative to the parent, so a file arrives
    // under its own name and a directory keeps its top-level folder.
    let root = path
        .parent()
        .context("cannot send the filesystem root")?
        .to_path_buf();

    let scratch = store::ScratchDir::create(match &args.store_dir {
        Some(dir) => dir.clone(),
        None => {
            // Our own corner of the directory, so ours to tidy: whatever
            // killed runs left here goes before we add to it.
            store::sweep(&root);
            store::send_dir(&root)
        }
    })?;
    let mp = progress::multi(!common.no_progress);
    let db = FsStore::load(scratch.path())
        .await
        .context("opening the blob store")?;

    // The provider reports who connects and how much of what it sends; that
    // stream is both the progress bar and the "we are done here" signal.
    let (event_tx, event_rx) = mpsc::channel(32);
    let blobs = BlobsProtocol::new(
        &db,
        Some(EventSender::new(
            event_tx,
            EventMask {
                connected: ConnectMode::Notify,
                get: RequestMode::NotifyLog,
                ..EventMask::DEFAULT
            },
        )),
    );

    let started = Instant::now();
    // Importing something big takes long enough to change one's mind about it.
    let imported = tokio::select! {
        imported = import(&path, &root, blobs.store(), &mp, args.jobs) => imported,
        () = &mut interrupted => Err(anyhow::anyhow!("interrupted")),
    };
    let (tag, collection, payload_size, sources) = match imported {
        Ok(imported) => imported,
        Err(err) => {
            // Nothing is being served yet, so there is no router to close the
            // store for us, and it has to be closed before `scratch` removes
            // the directory from under it.
            let _ = db.shutdown().await;
            return Err(err);
        }
    };
    let import_time = started.elapsed();

    let endpoint = match relay::bind(
        common.relay.clone(),
        &common.relay_token,
        vec![iroh_blobs::ALPN.to_vec()],
    )
    .await
    {
        Ok(endpoint) => endpoint,
        Err(err) => {
            // Still no router, so as above the store is ours to close.
            let _ = db.shutdown().await;
            return Err(err);
        }
    };
    let router = Router::builder(endpoint)
        .accept(iroh_blobs::ALPN, blobs.clone())
        .spawn();

    // The ticket carries the addresses we have at the time we build it, so it
    // has to wait until we know how we are reachable.
    let addressable = tokio::select! {
        addressable = relay::wait_addressable(router.endpoint(), &common.relay) => addressable,
        () = &mut interrupted => Err(anyhow::anyhow!("interrupted")),
    };
    if let Err(err) = addressable {
        // Shutting the router down also shuts down the store: the blobs
        // protocol handler owns that on our behalf.
        let _ = router.shutdown().await;
        return Err(err);
    }
    let ticket = BlobTicket::new(router.endpoint().addr(), tag.hash(), BlobFormat::HashSeq);

    if args.ticket_only {
        println!("{ticket}");
    } else {
        let kind = if path.is_dir() { "directory" } else { "file" };
        println!(
            "imported {kind} {} — {} file(s), {} in {}",
            path.display(),
            collection.len(),
            HumanBytes(payload_size),
            progress::took(import_time),
        );
        if common.verbose > 0 {
            for (name, hash) in collection.iter() {
                println!("    {} {name}", hash.fmt_short());
            }
        }
        println!();
        println!("ahole recv {ticket}");
        println!();
    }

    let (done_tx, done_rx) = oneshot::channel();
    let watcher = AbortOnDropHandle::new(tokio::spawn(watch_provider(
        mp.clone(),
        event_rx,
        payload_size,
        done_tx,
    )));

    let outcome = tokio::select! {
        done = done_rx, if !args.serve => done.map_or(Outcome::Stopped, Outcome::Sent),
        () = &mut interrupted => Outcome::Stopped,
        // Nobody can fetch this any more, and a receiver that tries is only
        // told the stream was reset — so say why, and stop.
        name = sources_changed(sources) => Outcome::SourceChanged(name),
    };

    // Dropping the tag unprotects the data; everything else here is about
    // letting the peer finish cleanly and clearing the bars before we print.
    drop(tag);
    drop(blobs);
    // `Router::shutdown` runs the blobs protocol handler's shutdown, which
    // closes the store for us — closing it again here would be an error.
    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, router.shutdown()).await;
    drop(router);
    drop(db);
    // The watcher ends when the provider lets go of its event channel. If the
    // shutdown above timed out that may never happen, and by now the signal
    // that could have got us out has been spent — so this wait is bounded
    // too, and dropping the handle aborts whatever is left.
    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, watcher).await;

    let summary = match outcome {
        Outcome::Sent(t) => format!(
            "sent {} to {} in {}",
            HumanBytes(t.bytes),
            t.peer,
            progress::took(t.elapsed)
        ),
        Outcome::Stopped => "stopped".to_string(),
        Outcome::SourceChanged(name) => {
            anyhow::bail!("{name} changed or was deleted while it was being served")
        }
    };
    if args.ticket_only {
        eprintln!("{summary}");
    } else {
        println!("{summary}");
    }
    Ok(())
}

/// Walks `path`, imports every regular file, and ties them together in a
/// [`Collection`] so that names and sizes travel with the data.
async fn import(
    path: &Path,
    root: &Path,
    db: &Store,
    mp: &MultiProgress,
    jobs: Option<usize>,
) -> Result<(TempTag, Collection, u64, Vec<Source>)> {
    let files = entries(path, root)?;
    let sources = files.clone();
    let overall = mp.add(progress::counter("importing"));
    overall.set_length(files.len() as u64);

    let parallelism = jobs.unwrap_or_else(num_cpus::get).max(1);
    let mut imports = std::pin::pin!(
        n0_future::stream::iter(files)
            .map(
                |Source {
                     name, path: file, ..
                 }| {
                    let db = db.clone();
                    let mp = mp.clone();
                    let overall = overall.clone();
                    async move {
                        let pb = mp.add(progress::bytes());
                        pb.set_message(name.clone());
                        let mut stream = db
                            .add_path_with_opts(AddPathOptions {
                                path: file,
                                // Serve the file from where it is instead of copying
                                // it into the store. Only the hashes end up there —
                                // and the file must not change while we serve it.
                                mode: ImportMode::TryReference,
                                format: BlobFormat::Raw,
                            })
                            .stream()
                            .await;
                        let mut size = 0;
                        let tag = loop {
                            let Some(item) = stream.next().await else {
                                return Err(ImportError::NoTag { name }.into());
                            };
                            match item {
                                AddProgressItem::Size(bytes) => {
                                    size = bytes;
                                    pb.set_length(bytes);
                                }
                                AddProgressItem::CopyProgress(offset) => pb.set_position(offset),
                                AddProgressItem::CopyDone => pb.set_position(0),
                                AddProgressItem::OutboardProgress(offset) => {
                                    pb.set_position(offset)
                                }
                                AddProgressItem::Error(source) => {
                                    pb.finish_and_clear();
                                    mp.remove(&pb);
                                    return Err(ImportError::Failed { name, source }.into());
                                }
                                AddProgressItem::Done(tag) => {
                                    pb.finish_and_clear();
                                    mp.remove(&pb);
                                    break tag;
                                }
                            }
                        };
                        overall.inc(1);
                        anyhow::Ok((name, tag, size))
                    }
                }
            )
            .buffered_unordered(parallelism)
    );
    let mut imported = Vec::new();
    while let Some(item) = imports.next().await {
        match item {
            Ok(item) => imported.push(item),
            // One file failing fails the send, so the rest need not finish.
            Err(err) => {
                let _ = mp.clear();
                return Err(err);
            }
        }
    }
    overall.finish_and_clear();
    mp.remove(&overall);

    imported.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
    let payload_size = imported.iter().map(|(_, _, size)| *size).sum();
    // The per-file tags must outlive the collection's own import: they are what
    // keeps the data from being collected before the collection protects it.
    let (collection, tags) = imported
        .into_iter()
        .map(|(name, tag, _)| ((name, tag.hash()), tag))
        .unzip::<_, _, Collection, Vec<_>>();
    let tag = collection.clone().store(db).await?;
    drop(tags);
    Ok((tag, collection, payload_size, sources))
}

/// A file on offer, and what it looked like when we found it.
///
/// Files are served from where they are, not from a copy, so one that changes
/// or disappears afterwards can no longer be sent. Size and modification time
/// are what we go by to notice.
#[derive(Debug, Clone)]
struct Source {
    name: String,
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

impl Source {
    fn changed(&self) -> bool {
        match std::fs::metadata(&self.path) {
            Ok(now) => {
                !now.is_file() || now.len() != self.len || now.modified().ok() != self.modified
            }
            Err(_) => true,
        }
    }
}

/// Resolves with the name of the first file that is no longer what it was
/// when it was imported, and not at all while every file is.
async fn sources_changed(sources: Vec<Source>) -> String {
    let sources = Arc::new(sources);
    loop {
        tokio::time::sleep(SOURCE_CHECK_INTERVAL).await;
        let sources = sources.clone();
        let changed = tokio::task::spawn_blocking(move || {
            sources
                .iter()
                .find(|source| source.changed())
                .map(|source| source.name.clone())
        });
        if let Ok(Some(name)) = changed.await {
            return name;
        }
    }
}

/// The files to import: every regular file under `path`, named relative to
/// `root`. Symlinks are skipped rather than followed.
fn entries(path: &Path, root: &Path) -> Result<Vec<Source>> {
    let mut files = Vec::new();
    for entry in WalkDir::new(path) {
        let entry = entry.context("walking the directory")?;
        if !entry.file_type().is_file() {
            continue;
        }
        let metadata = entry.metadata().context("walking the directory")?;
        let file = entry.into_path();
        let relative = file
            .strip_prefix(root)
            .expect("walkdir stays under the root it was given");
        let name = relative
            .to_str()
            .ok_or_else(|| ImportError::NotUtf8(relative.to_path_buf()))?
            // Collection names are '/'-separated regardless of the platform.
            .replace(std::path::MAIN_SEPARATOR, "/");
        files.push(Source {
            name,
            path: file,
            len: metadata.len(),
            modified: metadata.modified().ok(),
        });
    }
    if files.is_empty() {
        return Err(ImportError::Empty(path.to_path_buf()).into());
    }
    Ok(files)
}

/// One connected receiver, and how far it has got.
struct Peer {
    who: String,
    /// Bytes of whole files this connection has been sent. Kept per connection
    /// because two receivers that each got half do not add up to a transfer.
    sent: Arc<AtomicU64>,
    bar: Option<ProgressBar>,
    first_byte: Option<Instant>,
}

impl Peer {
    fn new(who: String) -> Self {
        Self {
            who,
            sent: Arc::new(AtomicU64::new(0)),
            bar: None,
            first_byte: None,
        }
    }

    fn has_it_all(&self, payload_size: u64) -> bool {
        self.sent.load(Ordering::Relaxed) >= payload_size
    }

    fn transfer(&self, payload_size: u64) -> Transfer {
        Transfer {
            peer: self.who.clone(),
            bytes: self.sent.load(Ordering::Relaxed).min(payload_size),
            elapsed: self.first_byte.map(|t| t.elapsed()).unwrap_or_default(),
        }
    }

    fn clear_bar(&mut self, mp: &MultiProgress) {
        if let Some(pb) = self.bar.take() {
            pb.finish_and_clear();
            mp.remove(&pb);
        }
    }
}

/// Turns provider events into progress bars, one per receiver, and decides
/// when the transfer is over: one receiver has been sent every file in full,
/// and has hung up (or two seconds have passed, in case it hangs around).
async fn watch_provider(
    mp: MultiProgress,
    mut events: mpsc::Receiver<ProviderMessage>,
    payload_size: u64,
    done: oneshot::Sender<Transfer>,
) {
    let unknown = || Peer::new("?".to_string());
    let mut peers: HashMap<u64, Peer> = HashMap::new();
    let mut requests = FuturesUnordered::new();
    let mut done = Some(done);
    // Who the grace period is running for, while it runs.
    let mut finished: Option<Transfer> = None;
    let mut grace: Option<Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        tokio::select! {
            biased;
            event = events.recv() => {
                let Some(event) = event else { break };
                match event {
                    ProviderMessage::ClientConnectedNotify(msg) => {
                        let who = msg
                            .endpoint_id
                            .map(|id| id.fmt_short().to_string())
                            .unwrap_or_else(|| "?".to_string());
                        peers.entry(msg.connection_id).or_insert_with(unknown).who = who;
                    }
                    ProviderMessage::ConnectionClosed(msg) => {
                        let Some(mut peer) = peers.remove(&msg.connection_id) else {
                            continue;
                        };
                        peer.clear_bar(&mp);
                        // The peer got everything and went away: that is the
                        // cleanest possible "we are finished" signal.
                        if peer.has_it_all(payload_size) && let Some(tx) = done.take() {
                            let _ = tx.send(peer.transfer(payload_size));
                        }
                    }
                    ProviderMessage::GetRequestReceivedNotify(msg) => {
                        let id = msg.connection_id;
                        let peer = peers.entry(id).or_insert_with(unknown);
                        peer.first_byte.get_or_insert_with(Instant::now);
                        let pb = peer
                            .bar
                            .get_or_insert_with(|| {
                                let pb = mp.add(progress::bytes());
                                pb.set_length(payload_size);
                                pb.set_message("sending");
                                pb
                            })
                            .clone();
                        let sent = peer.sent.clone();
                        let ranges = msg.request.ranges.clone();
                        requests.push(async move {
                            track_request(pb, sent, ranges, msg.rx).await;
                            id
                        });
                    }
                    _ => {}
                }
            }
            Some(id) = requests.next(), if !requests.is_empty() => {
                if grace.is_none()
                    && let Some(peer) = peers.get(&id)
                    && peer.has_it_all(payload_size)
                {
                    // Everything is on the wire. Give the peer a moment to
                    // close the connection itself before we pull it down.
                    finished = Some(peer.transfer(payload_size));
                    grace = Some(Box::pin(tokio::time::sleep(Duration::from_secs(2))));
                }
            }
            () = async { grace.as_mut().expect("guarded by is_some").await }, if grace.is_some() => {
                grace = None;
                if let Some(transfer) = finished.take()
                    && let Some(tx) = done.take()
                {
                    let _ = tx.send(transfer);
                }
            }
        }
    }

    for peer in peers.values_mut() {
        peer.clear_bar(&mp);
    }
}

/// Follows one get request: drives the receiver's bar while it runs, and adds
/// each file to that receiver's `sent` once the provider has sent all of it.
///
/// A file only counts when the request asked for the whole of it. A receiver
/// starts by probing the last chunk of every file to learn the sizes and then
/// fetches the two blobs that carry the names, and the provider's stats report
/// all of that as payload bytes — for a file that fits in one chunk the probe
/// even hands over the entire file. Counting bytes on the wire would have us
/// believe a small transfer finished before it began.
async fn track_request(
    pb: ProgressBar,
    sent: Arc<AtomicU64>,
    ranges: ChunkRangesSeq,
    mut updates: irpc::channel::mpsc::Receiver<RequestUpdate>,
) {
    // The size of the file going out right now, if it is one that counts.
    let mut in_flight: Option<u64> = None;
    while let Ok(Some(update)) = updates.recv().await {
        match update {
            RequestUpdate::Started(started) => {
                debug!(index = started.index, size = started.size, "sending blob");
                // The provider only moves on to the next blob after the last
                // one went out, so this is also the end of the previous file.
                sent.fetch_add(in_flight.take().unwrap_or(0), Ordering::Relaxed);
                if started.index >= FIRST_PAYLOAD_INDEX && ranges[started.index].is_all() {
                    in_flight = Some(started.size);
                }
                pb.set_position(sent.load(Ordering::Relaxed));
            }
            RequestUpdate::Progress(p) => {
                if let Some(size) = in_flight {
                    pb.set_position(sent.load(Ordering::Relaxed) + p.end_offset.min(size));
                }
            }
            RequestUpdate::Completed(_) => {
                sent.fetch_add(in_flight.take().unwrap_or(0), Ordering::Relaxed);
                pb.set_position(sent.load(Ordering::Relaxed));
            }
            RequestUpdate::Aborted(_) => {
                in_flight = None;
                pb.set_position(sent.load(Ordering::Relaxed));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_file_is_named_after_itself() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("holiday.zip");
        std::fs::write(&file, b"data").unwrap();

        let files = entries(&file, dir.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "holiday.zip");
    }

    #[test]
    fn a_directory_keeps_its_top_level_folder() {
        let dir = tempfile::tempdir().unwrap();
        let holiday = dir.path().join("holiday");
        std::fs::create_dir_all(holiday.join("raw")).unwrap();
        std::fs::write(holiday.join("notes.txt"), b"hi").unwrap();
        std::fs::write(holiday.join("raw/IMG_1.jpg"), b"jpeg").unwrap();

        let mut names: Vec<_> = entries(&holiday, dir.path())
            .unwrap()
            .into_iter()
            .map(|source| source.name)
            .collect();
        names.sort();
        assert_eq!(names, ["holiday/notes.txt", "holiday/raw/IMG_1.jpg"]);
    }

    #[test]
    fn a_source_that_changes_or_goes_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("kept.txt");
        let grown = dir.path().join("grown.txt");
        let gone = dir.path().join("gone.txt");
        for file in [&kept, &grown, &gone] {
            std::fs::write(file, b"data").unwrap();
        }
        let sources = entries(dir.path(), dir.path()).unwrap();
        assert!(sources.iter().all(|source| !source.changed()));

        std::fs::write(&grown, b"more data").unwrap();
        std::fs::remove_file(&gone).unwrap();
        let mut changed: Vec<_> = sources
            .iter()
            .filter(|source| source.changed())
            .map(|source| source.name.as_str())
            .collect();
        changed.sort();
        assert_eq!(changed, ["gone.txt", "grown.txt"]);
    }

    #[test]
    fn an_empty_directory_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(entries(&empty, dir.path()).is_err());
    }
}
