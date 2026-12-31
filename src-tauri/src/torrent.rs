//! Loopback byte-range transport for the current peer-to-peer video.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, Method, Response, StatusCode};
use axum::{routing::get, Router};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session, SessionOptions,
};
use librqbit_core::network_policy::NetworkPolicy;
use lighthouse_addon::Stream;
use lighthouse_metadata::TorrentSource;
use lighthouse_player::GatedStream;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const OPEN_TIMEOUT: Duration = Duration::from_secs(22);
const READ_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_FILE_BYTES: u64 = 24 * 1024 * 1024 * 1024;
/// How many torrents stay described, so that a second Play skips the lookup.
const MAX_KNOWN: usize = 24;

pub struct TorrentHost {
    address: SocketAddr,
    active: Mutex<Option<(Uuid, Weak<ActiveTorrent>)>>,
    session: OnceCell<Arc<Session>>,
    requests: Arc<Semaphore>,
    one_torrent: Arc<Semaphore>,
    directory: PathBuf,
    network: Arc<NetworkPolicy>,
    initial_peers: Vec<SocketAddr>,
    known: Mutex<VecDeque<(String, Arc<OnceCell<Contents>>)>>,
}

/// What a swarm said is inside a torrent.
struct Contents {
    files: Vec<VideoFile>,
    torrent: Bytes,
    peers: Vec<SocketAddr>,
}

struct VideoFile {
    index: usize,
    length: u64,
    path: PathBuf,
}

struct ActiveTorrent {
    source: TorrentSource,
    episode: Option<(u32, u32)>,
    cancellation: CancellationToken,
    file: OnceCell<TorrentFile>,
}

pub struct TorrentLease(Arc<ActiveTorrent>);

impl Drop for TorrentLease {
    fn drop(&mut self) {
        self.0.cancellation.cancel();
    }
}

struct TorrentFile {
    session: Arc<Session>,
    torrent: Arc<ManagedTorrent>,
    index: usize,
    length: u64,
    directory: Option<tempfile::TempDir>,
    slot: Option<OwnedSemaphorePermit>,
}

impl Drop for TorrentFile {
    fn drop(&mut self) {
        let session = self.session.clone();
        let id = self.torrent.id();
        let directory = self.directory.take();
        let slot = self.slot.take();
        tauri::async_runtime::spawn(async move {
            if session.delete(id.into(), true).await.is_err() {
                tracing::warn!("Could not release the torrent playback session");
            }
            drop(directory);
            drop(slot);
        });
    }
}

impl TorrentHost {
    pub async fn start(directory: PathBuf) -> io::Result<Arc<Self>> {
        Self::bind(
            directory,
            Arc::new(NetworkPolicy::public_internet()),
            Vec::new(),
        )
        .await
    }

    async fn bind(
        directory: PathBuf,
        network: Arc<NetworkPolicy>,
        initial_peers: Vec<SocketAddr>,
    ) -> io::Result<Arc<Self>> {
        tokio::fs::create_dir_all(&directory).await?;
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let host = Arc::new(Self {
            address: listener.local_addr()?,
            active: Mutex::new(None),
            session: OnceCell::new(),
            requests: Arc::new(Semaphore::new(6)),
            one_torrent: Arc::new(Semaphore::new(1)),
            directory,
            network,
            initial_peers,
            known: Mutex::default(),
        });
        let router = Router::new()
            .route("/{id}/video", get(serve_video))
            .with_state(host.clone());
        tauri::async_runtime::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "Local video transport stopped");
            }
        });
        Ok(host)
    }

    pub fn activate(
        &self,
        source: TorrentSource,
        episode: Option<(u32, u32)>,
    ) -> Result<(GatedStream, TorrentLease), String> {
        let id = Uuid::new_v4();
        let base = Url::parse(&format!("http://{}/", self.address))
            .map_err(|_| "Local video transport is unavailable")?;
        let url = base
            .join(&format!("{id}/video"))
            .map_err(|_| "Invalid video address")?;
        let gate = GatedStream::from_stream(
            &Stream {
                url: Some(url.into()),
                ..Stream::default()
            },
            Some(&base),
        )
        .map_err(|_| "Local video transport is unavailable")?;
        let active = Arc::new(ActiveTorrent {
            source,
            episode,
            cancellation: CancellationToken::new(),
            file: OnceCell::new(),
        });
        let mut slot = self
            .active
            .lock()
            .map_err(|_| "Local video transport is unavailable")?;
        if let Some(previous) = slot.take().and_then(|(_, previous)| previous.upgrade()) {
            previous.cancellation.cancel();
        }
        *slot = Some((id, Arc::downgrade(&active)));
        Ok((gate, TorrentLease(active)))
    }

    /// Join the peer network. It takes seconds the first time, so it happens
    /// while the viewer still reads the details page. Asks for no title.
    pub async fn session(&self) -> Result<Arc<Session>, ()> {
        self.session
            .get_or_try_init(|| async {
                Session::new_with_opts(
                    self.directory.clone(),
                    SessionOptions {
                        dht: self
                            .initial_peers
                            .is_empty()
                            .then(|| librqbit::DhtSessionConfig {
                                persistence: None,
                                ..Default::default()
                            }),
                        network_policy: Some(self.network.clone()),
                        disable_trackers: !self.initial_peers.is_empty(),
                        disable_upload: true,
                        disable_local_service_discovery: true,
                        peer_limit: Some(36),
                        concurrent_init_limit: Some(1),
                        ..Default::default()
                    },
                )
                .await
            })
            .await
            .cloned()
            .map_err(|_| ())
    }

    fn contents(&self, source: &TorrentSource) -> Arc<OnceCell<Contents>> {
        let mut known = self
            .known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, cell)) = known.iter().find(|(hash, _)| *hash == source.info_hash) {
            return cell.clone();
        }
        let cell = Arc::new(OnceCell::new());
        known.push_back((source.info_hash.clone(), cell.clone()));
        if known.len() > MAX_KNOWN {
            known.pop_front();
        }
        cell
    }

    /// Whether some peer has already described this torrent, which also
    /// means that peers are there.
    pub fn is_reachable(&self, source: &TorrentSource) -> bool {
        self.contents(source)
            .get()
            .is_some_and(|contents| !contents.files.is_empty())
    }

    /// Ask the swarms of several torrents at the same time. The first that
    /// answers is the one worth playing.
    pub fn look_up(self: &Arc<Self>, sources: Vec<TorrentSource>) {
        for source in sources {
            let host = self.clone();
            tauri::async_runtime::spawn(async move {
                let cell = host.contents(&source);
                let _ = tokio::time::timeout(
                    OPEN_TIMEOUT,
                    cell.get_or_try_init(|| host.describe(&source)),
                )
                .await;
            });
        }
    }

    async fn describe(&self, source: &TorrentSource) -> Result<Contents, ()> {
        let session = self.session().await?;
        let options = AddTorrentOptions {
            list_only: true,
            trackers: Some(source.trackers.clone()),
            initial_peers: Some(self.initial_peers.clone()),
            output_folder: Some(self.directory.to_str().ok_or(())?.to_owned()),
            ..Default::default()
        };
        let magnet = format!("magnet:?xt=urn:btih:{}", source.info_hash);
        let AddTorrentResponse::ListOnly(metadata) = session
            .add_torrent(AddTorrent::from_url(magnet), Some(options))
            .await
            .map_err(|_| ())?
        else {
            return Err(());
        };
        let files = metadata
            .info
            .iter_file_details()
            .enumerate()
            .filter_map(|(index, file)| {
                let path = file.filename.to_pathbuf();
                let extension = path.extension()?.to_str()?.to_ascii_lowercase();
                let attrs = file.attrs();
                let playable = matches!(
                    extension.as_str(),
                    "mp4" | "m4v" | "mkv" | "webm" | "avi" | "mov" | "ts" | "mpeg" | "mpg"
                );
                (playable
                    && !attrs.symlink
                    && !attrs.padding
                    && (1..=MAX_FILE_BYTES).contains(&file.len))
                .then_some(VideoFile {
                    index,
                    length: file.len,
                    path,
                })
            })
            .collect();
        Ok(Contents {
            files,
            torrent: metadata.torrent_bytes,
            peers: metadata.seen_peers,
        })
    }

    async fn open(&self, active: &ActiveTorrent) -> Result<TorrentFile, ()> {
        let source = &active.source;
        let cell = self.contents(source);
        let contents = cell.get_or_try_init(|| self.describe(source)).await?;
        let slot = self
            .one_torrent
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ())?;
        let session = self.session().await?;
        let directory = tempfile::Builder::new()
            .prefix("play-")
            .tempdir_in(&self.directory)
            .map_err(|_| ())?;
        let output_folder = directory.path().to_str().ok_or(())?.to_owned();
        let mut candidates: Vec<&VideoFile> = contents
            .files
            .iter()
            .filter(|file| source.file_index.is_none_or(|index| index == file.index))
            .collect();
        if let Some((season, episode)) = active
            .episode
            .filter(|_| source.file_index.is_none() && candidates.len() > 1)
        {
            let season_tag = format!("s{season:02}e{episode:02}");
            let alternate_tag = format!("{season}x{episode:02}");
            candidates.retain(|file| {
                let filename = file
                    .path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                [&season_tag, &alternate_tag].iter().any(|tag| {
                    filename
                        .match_indices(tag.as_str())
                        .any(|(index, matched)| {
                            !filename
                                .as_bytes()
                                .get(index + matched.len())
                                .is_some_and(u8::is_ascii_digit)
                        })
                })
            });
        }
        let &VideoFile { index, length, .. } = candidates
            .into_iter()
            .max_by_key(|file| file.length)
            .ok_or(())?;
        let torrent = session
            .add_torrent(
                AddTorrent::from_bytes(contents.torrent.clone()),
                Some(AddTorrentOptions {
                    only_files: Some(vec![index]),
                    trackers: Some(source.trackers.clone()),
                    output_folder: Some(output_folder),
                    initial_peers: Some(contents.peers.clone()),
                    ..Default::default()
                }),
            )
            .await
            .map_err(|_| ())?
            .into_handle()
            .ok_or(())?;
        Ok(TorrentFile {
            session,
            torrent,
            index,
            length,
            directory: Some(directory),
            slot: Some(slot),
        })
    }
}

async fn serve_video(
    State(host): State<Arc<TorrentHost>>,
    Path(id): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response<Body>, StatusCode> {
    let id = Uuid::parse_str(&id).map_err(|_| StatusCode::NOT_FOUND)?;
    let active = host
        .active
        .lock()
        .ok()
        .and_then(|entry| {
            entry
                .as_ref()
                .filter(|(key, _)| *key == id)
                .and_then(|(_, active)| active.upgrade())
        })
        .ok_or(StatusCode::NOT_FOUND)?;
    let permit = host
        .requests
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let file = tokio::select! {
        biased;
        _ = active.cancellation.cancelled() => return Err(StatusCode::NOT_FOUND),
        file = tokio::time::timeout(OPEN_TIMEOUT, active.file.get_or_try_init(|| host.open(&active))) => {
            file.map_err(|_| StatusCode::GATEWAY_TIMEOUT)?.map_err(|_| StatusCode::BAD_GATEWAY)?
        }
    };
    let total = file.length;
    let range = headers.get(header::RANGE);
    let parsed_range = range
        .map(|header| header.to_str())
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let (start, end) = match byte_range(parsed_range, total) {
        Some(bounds) => bounds,
        None => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        }
    };
    let length = end - start + 1;
    let mut response = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "no-store");
    if range.is_some() {
        response = response.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    if method == Method::HEAD {
        return response
            .body(Body::empty())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut reader = file
        .torrent
        .clone()
        .stream_with_read_ahead(file.index, 8 * 1024 * 1024)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    reader
        .seek(io::SeekFrom::Start(start))
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let body = futures::stream::try_unfold(
        (reader, length, active, permit),
        |(mut reader, remaining, active, permit)| async move {
            if remaining == 0 {
                return Ok(None);
            }
            let mut chunk = vec![0; remaining.min(64 * 1024) as usize];
            let read = tokio::select! {
                biased;
                _ = active.cancellation.cancelled() => return Err(io::Error::new(io::ErrorKind::Interrupted, "Video changed")),
                read = tokio::time::timeout(READ_TIMEOUT, reader.read(&mut chunk)) => read
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Video data did not arrive"))??,
            };
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Incomplete video data",
                ));
            }
            chunk.truncate(read);
            Ok(Some((
                Bytes::from(chunk),
                (reader, remaining - read as u64, active, permit),
            )))
        },
    );
    response
        .body(Body::from_stream(body))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn byte_range(header: Option<&str>, total: u64) -> Option<(u64, u64)> {
    let last = total.checked_sub(1)?;
    let Some(header) = header else {
        return Some((0, last));
    };
    let (start, end) = header.strip_prefix("bytes=")?.split_once('-')?;
    if start.is_empty() {
        let suffix = end.parse::<u64>().ok().filter(|suffix| *suffix > 0)?;
        return Some((total.saturating_sub(suffix), last));
    }
    let start = start.parse::<u64>().ok()?;
    let end = if end.is_empty() {
        last
    } else {
        end.parse::<u64>().ok()?.min(last)
    };
    (start <= end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit::{CreateTorrentOptions, ListenerOptions};
    use librqbit_core::network_policy::{Destination, Traffic};
    use lighthouse_player::{EngineEvent, MpvEngine, ThreadedEngine};

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn seeded_torrent_delivers_seekable_ranges_and_releases_the_source() {
        let fixture = tempfile::tempdir().unwrap();
        let clip = fixture.path().join("verification.mp4");
        let video_path = std::env::var_os("LIGHTHOUSE_TEST_TORRENT_VIDEO");
        let payload = if let Some(path) = &video_path {
            std::fs::read(path).unwrap()
        } else {
            (0..256 * 1024).map(|index| (index % 197) as u8).collect()
        };
        std::fs::write(&clip, &payload).unwrap();
        let seeder = Session::new_with_opts(
            fixture.path().to_owned(),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                listen: Some(ListenerOptions {
                    listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                    ipv4_only: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (metadata, handle) = seeder
            .create_and_serve_torrent(
                &clip,
                CreateTorrentOptions {
                    piece_length: Some(16 * 1024),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle.wait_until_completed())
            .await
            .unwrap()
            .unwrap();
        let peer = seeder.listen_addr().unwrap();
        let network =
            Arc::new(NetworkPolicy::pinned([Destination::new(peer, Traffic::PeerTcp)]).unwrap());
        let host = TorrentHost::bind(fixture.path().join("playback"), network, vec![peer])
            .await
            .unwrap();
        let source = TorrentSource {
            info_hash: metadata.info_hash().as_string(),
            file_index: Some(0),
            resolution: None,
            addon_id: "lighthouse.test".into(),
            seed_hint: Some(1),
            camera_copy: false,
            trackers: Vec::new(),
            file_name: None,
        };
        let (gate, lease) = host.activate(source, None).unwrap();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .build()
            .unwrap();
        let response = client
            .get(gate.url().clone())
            .header(header::RANGE.as_str(), "bytes=65536-70000")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 206);
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            &payload[65536..=70000]
        );
        if let (Some(dll), Some(_)) = (std::env::var_os("LIGHTHOUSE_TEST_MPV_DLL"), video_path) {
            let (mut engine, cause) = ThreadedEngine::spawn_factory(move || {
                lighthouse_player::load_from_or_unavailable(std::path::Path::new(&dll), None)
            });
            assert!(cause.is_none(), "{cause:?}");
            engine.load(&gate, 0.0).unwrap();
            tokio::time::timeout(Duration::from_secs(12), async {
                loop {
                    match engine.poll_event() {
                        Some(EngineEvent::Position { position_secs, .. })
                            if position_secs > 0.15 =>
                        {
                            break
                        }
                        Some(EngineEvent::Error(error)) => panic!("{error}"),
                        _ => tokio::time::sleep(Duration::from_millis(25)).await,
                    }
                }
            })
            .await
            .expect("libmpv decodes the seeded torrent");
            engine.seek_to(4.0).unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if matches!(
                        engine.poll_event(),
                        Some(EngineEvent::Position { position_secs, .. }) if position_secs >= 3.9
                    ) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("libmpv seeks in the seeded torrent");
            engine.stop().unwrap();
        }
        drop(lease);
        assert_eq!(
            client
                .get(gate.url().clone())
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            404
        );
        seeder.stop().await;
    }
}
