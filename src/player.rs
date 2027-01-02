//! HTTP streaming -> symphonia decode (MP3/AAC/Ogg/FLAC/WAV) -> 48 kHz stereo S16_LE
//! -> `music.pcm` RPC routing (multiroom, stereo pair, Room EQ, Bluetooth A2DP) -> aplay/mini1-pcm.
use crate::{aac, hls};
use crate::icy::{Chunk, ChannelMediaSource};
use crate::meta::{self, Event, Info, Track};
use crate::shout;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use jarvis_plugin_sdk::{json, process::HostLink};
use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{self, CODEC_TYPE_NULL, CodecParameters, Decoder, DecoderOptions},
    formats::{FormatOptions, FormatReader},
    io::{MediaSource, MediaSourceStream},
    meta::{MetadataOptions, MetadataRevision, StandardTagKey},
    probe::Hint,
};
use tokio::io::AsyncWriteExt;

const OUT_RATE: usize = 48_000;
const CHANNELS: usize = 2;
const FRAME_SAMPLES: usize = 960; // 20 ms at 48 kHz
const FRAME_BYTES: usize = FRAME_SAMPLES * CHANNELS * 2; // 3840 bytes
const BYTES_PER_SEC: f64 = (OUT_RATE * CHANNELS * 2) as f64;
const USER_AGENT: &str = "YaJarvis-Radio/0.1";

pub fn mini1_helper(data: &Path) -> Option<PathBuf> {
    data.ancestors()
        .skip(1)
        .map(|dir| dir.join("mini1-pcm"))
        .chain([PathBuf::from("/data/opt/jarvisd/mini1-pcm")])
        .find(|path| path.is_file())
}

fn downmix(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    for frame in data.chunks_exact(4) {
        let left = i16::from_le_bytes([frame[0], frame[1]]) as i32;
        let right = i16::from_le_bytes([frame[2], frame[3]]) as i32;
        out.extend_from_slice(&(((left + right) / 2) as i16).to_le_bytes());
    }
}

fn output_command(helper: Option<&Path>, device: Option<&str>) -> tokio::process::Command {
    let path_env = "/opt/sbin:/opt/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    match (device, helper) {
        (Some(dev), _) => {
            let aplay = if Path::new("/usr/bin/aplay").exists() {
                "/usr/bin/aplay"
            } else {
                "aplay"
            };
            let mut cmd = tokio::process::Command::new(aplay);
            cmd.env("PATH", path_env).args([
                "-q", "-D", dev, "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2",
            ]);
            cmd
        }
        (None, Some(helper)) => {
            let mut cmd = tokio::process::Command::new(helper);
            cmd.env("PATH", path_env)
                .env("LD_LIBRARY_PATH", "/system/vendor/quasar/libs")
                .arg("48000");
            cmd
        }
        (None, None) => {
            let aplay = if Path::new("/usr/bin/aplay").exists() {
                "/usr/bin/aplay"
            } else {
                "aplay"
            };
            let mut cmd = tokio::process::Command::new(aplay);
            cmd.env("PATH", path_env).args([
                "-q", "-D", "default", "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2",
            ]);
            cmd
        }
    }
}

struct Aplay(Option<tokio::process::Child>);

impl Drop for Aplay {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if child.id().is_none() {
            return;
        }
        // aplay closes ALSA's shared dmix mixer cleanly on SIGINT;
        // SIGKILL can leave the shared IPC semaphore wedged (blocking YouTube and mediad chimes).
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if tokio::time::timeout(Duration::from_secs(1), child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
            });
        }
    }
}

struct RoomOutput {
    host: HostLink,
    active: bool,
    paced: bool,
    probe: Option<Instant>,
    first: bool,
    logged_ok: bool,
    device: Option<String>,
    available: bool,
}

impl RoomOutput {
    fn new(host: HostLink) -> Self {
        Self {
            host,
            active: false,
            paced: true,
            probe: Some(Instant::now()),
            first: true,
            logged_ok: false,
            device: None,
            available: true,
        }
    }

    async fn route(&mut self, pcm: &[u8]) -> Option<Vec<u8>> {
        if !self.available {
            return None;
        }
        if !self.active && (pcm.is_empty() || self.probe.is_none_or(|t| t > Instant::now())) {
            return None;
        }
        let params = json!({"first": self.first, "pcm": B64.encode(pcm)});
        self.first = false;
        let reply = match self
            .host
            .call("music.pcm", params, Duration::from_secs(2))
            .await
        {
            Ok(v) => {
                if !self.logged_ok {
                    self.logged_ok = true;
                    eprintln!(
                        "radio: music.pcm active={} paced={} device={:?}",
                        v["active"], v["paced"], v["device"]
                    );
                }
                v
            }
            Err(err) => {
                eprintln!("radio: music.pcm unavailable ({err}), falling back to local output");
                self.active = false;
                self.paced = true;
                self.probe = None;
                self.device = None;
                self.available = false;
                return None;
            }
        };
        self.device = reply["device"]
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.is_empty());
        self.active = reply["active"].as_bool().unwrap_or(false);
        self.paced = reply["paced"].as_bool().unwrap_or(true);
        if !self.active {
            self.probe = Some(Instant::now() + Duration::from_millis(350));
        }
        let local = B64.decode(reply["pcm"].as_str()?).ok()?;
        (local.len() % 4 == 0).then_some(local)
    }
}

fn hint_for(url: &str, content_type: Option<&str>) -> Hint {
    let mut hint = Hint::new();
    if let Some(ct) = content_type {
        let low = ct.to_ascii_lowercase();
        if low.contains("mpeg") || low.contains("mp3") {
            hint.with_extension("mp3");
        } else if low.contains("aac") {
            hint.with_extension("aac");
        } else if low.contains("ogg") || low.contains("vorbis") {
            hint.with_extension("ogg");
        } else if low.contains("flac") {
            hint.with_extension("flac");
        } else if low.contains("wav") {
            hint.with_extension("wav");
        }
        hint.mime_type(ct.split(';').next().unwrap_or(ct).trim());
    }
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".mp3") {
        hint.with_extension("mp3");
    } else if path.ends_with(".aac") || path.ends_with(".aacp") {
        hint.with_extension("aac");
    } else if path.ends_with(".ogg") || path.ends_with(".oga") {
        hint.with_extension("ogg");
    } else if path.ends_with(".flac") {
        hint.with_extension("flac");
    } else if path.ends_with(".m4a") || path.ends_with(".mp4") {
        hint.with_extension("m4a");
    }
    hint
}

fn codec_name(params: &CodecParameters) -> &'static str {
    match params.codec {
        codecs::CODEC_TYPE_MP3 => "MP3",
        codecs::CODEC_TYPE_MP2 | codecs::CODEC_TYPE_MP1 => "MPEG",
        codecs::CODEC_TYPE_AAC => "AAC",
        codecs::CODEC_TYPE_VORBIS => "Ogg Vorbis",
        codecs::CODEC_TYPE_FLAC => "FLAC",
        _ => "",
    }
}

/// Comments of Ogg, FLAC and M4A, ID3 at the beginning of an MP3.
fn tagged_track(revision: &MetadataRevision) -> Option<Track> {
    let mut track = Track::default();
    for tag in revision.tags() {
        let value = tag.value.to_string();
        let value = meta::decode(value.trim().as_bytes());
        match tag.std_key {
            Some(StandardTagKey::TrackTitle) => track.title = value,
            Some(StandardTagKey::Artist) => track.artist = value,
            Some(StandardTagKey::Album) => track.album = value,
            Some(StandardTagKey::Date | StandardTagKey::OriginalDate) => track.year = meta::year(&value),
            _ => {}
        }
    }
    if track.artist.is_empty() {
        let split = Track::from_line(&track.title);
        (track.artist, track.title) = (split.artist, split.title);
    }
    (!track.is_empty()).then_some(track)
}

/// The track to play and its decoder.
fn open_track(format: &dyn FormatReader) -> Result<(u32, Box<dyn Decoder>, &'static str), String> {
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("в потоке нет аудиодорожки")?;
    let decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("не удалось создать декодер: {e}"))?;
    eprintln!(
        "radio: decoder ready codec={:?} rate={:?} ch={:?}",
        track.codec_params.codec,
        track.codec_params.sample_rate,
        track.codec_params.channels.map(|c| c.count())
    );
    Ok((track.id, decoder, codec_name(&track.codec_params)))
}

/// Приводит звук любого декодера к 48 кГц стерео и режет на кадры по 20 мс.
pub struct Speaker {
    pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    out: Vec<u8>,
    pos: f64,
    last: Option<(f32, f32)>,
}

impl Speaker {
    pub fn new(pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>) -> Self {
        Self { pcm_tx, out: Vec::with_capacity(FRAME_BYTES), pos: 0.0, last: None }
    }

    /// `false` — слушать больше некому.
    pub fn play(&mut self, samples: &[f32], ch: usize, rate: f64) -> bool {
        let frames = samples.len() / ch.max(1);
        if frames == 0 || rate <= 0.0 {
            return true;
        }
        let at = |i: usize| (samples[i * ch], if ch > 1 { samples[i * ch + 1] } else { samples[i * ch] });
        let step = rate / OUT_RATE as f64;
        let mut cursor = self.pos;
        while (cursor as usize) < frames {
            let i0 = cursor as usize;
            let frac = (cursor - i0 as f64) as f32;
            let now = at(i0);
            let (from, to) = match self.last {
                Some(last) if i0 == 0 => (last, now),
                _ if i0 + 1 < frames => (now, at(i0 + 1)),
                _ => (now, now),
            };
            for (a, b) in [(from.0, to.0), (from.1, to.1)] {
                let value = ((a + (b - a) * frac).clamp(-1.0, 1.0) * 32767.0).round() as i16;
                self.out.extend_from_slice(&value.to_le_bytes());
            }
            if self.out.len() == FRAME_BYTES {
                let frame = std::mem::replace(&mut self.out, Vec::with_capacity(FRAME_BYTES));
                if self.pcm_tx.blocking_send(frame).is_err() {
                    return false;
                }
            }
            cursor += step;
        }
        self.pos = cursor - frames as f64;
        self.last = Some(at(frames - 1));
        true
    }
}

fn decode_thread(
    source: ChannelMediaSource,
    hint: Hint,
    pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    on_event: Arc<dyn Fn(Event) + Send + Sync>,
    maybe_aac: bool,
) -> Result<(), String> {
    let mut speaker = Speaker::new(pcm_tx);
    let source: Box<dyn MediaSource> = if maybe_aac {
        let (peeked, adts) = aac::peek(source);
        if adts {
            aac::play(peeked, &cancel, &mut speaker, |codec| on_event(Event::Codec(codec.into())));
            return Ok(());
        }
        Box::new(peeked)
    } else {
        Box::new(source)
    };
    let mss = MediaSourceStream::new(source, Default::default());
    let mut probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("не удалось распознать формат потока: {e}"))?;

    if let Some(track) = probed.metadata.get().and_then(|m| m.current().and_then(tagged_track)) {
        on_event(Event::Track(track));
    }
    let mut format = probed.format;
    let (mut track_id, mut decoder, codec) = open_track(format.as_ref())?;
    on_event(Event::Codec(codec.into()));

    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    while !cancel.load(Ordering::Relaxed) {
        if let Some(revision) = format.metadata().skip_to_latest()
            && let Some(track) = tagged_track(revision)
        {
            on_event(Event::Track(track));
        }
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::ResetRequired) => {
                // Ogg radio starts a new logical stream for every song.
                (track_id, decoder, _) = open_track(format.as_ref())?;
                sample_buf = None;
                continue;
            }
            Err(symphonia::core::errors::Error::IoError(err))
                if err.kind() == io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(_) => continue,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(_) => continue,
        };
        let spec = *decoded.spec();
        let src_rate = spec.rate as f64;
        let ch = spec.channels.count().max(1);
        let frames = decoded.frames();
        if frames == 0 || src_rate <= 0.0 {
            continue;
        }
        let buf = sample_buf.get_or_insert_with(|| {
            SampleBuffer::<f32>::new(decoded.capacity() as u64, spec)
        });
        if buf.capacity() < frames * ch {
            *buf = SampleBuffer::<f32>::new((frames * ch) as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        let samples = buf.samples();

        if !speaker.play(samples, ch, src_rate) {
            return Ok(());
        }
    }
    Ok(())
}

/// Ответ сервера с потоком: обычный HTTP или старый Shoutcast.
enum Opened {
    Http(reqwest::Response),
    Icy(shout::Reply),
}

impl Opened {
    fn header(&self, name: &str) -> Option<&[u8]> {
        match self {
            Self::Http(response) => response.headers().get(name).map(|v| v.as_bytes()),
            Self::Icy(reply) => reply.header(name),
        }
    }

    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        match self {
            Self::Http(response) => response.chunk().await.map(|part| part.map(|p| p.to_vec())).map_err(|e| e.to_string()),
            Self::Icy(reply) => reply.chunk().await.map_err(|e| e.to_string()),
        }
    }
}

async fn open_stream(client: &reqwest::Client, url: &str, referer: &str) -> Result<Opened, String> {
    match client.get(url).header("Icy-MetaData", "1").send().await {
        Ok(response) if response.status().is_success() => Ok(Opened::Http(response)),
        Ok(response) => Err(format!("сервер вернул HTTP {}", response.status().as_u16())),
        // Сервер ответил, но не по HTTP: так делает старый Shoutcast.
        Err(e) if !e.is_connect() && !e.is_timeout() && !e.is_redirect() => {
            let at = e.url().map_or(url, |u| u.as_str()).to_string();
            shout::open(&at, referer, USER_AGENT).await.map(Opened::Icy).map_err(|_| format!("не удалось подключиться к потоку: {e}"))
        }
        Err(e) => Err(format!("не удалось подключиться к потоку: {e}")),
    }
}

pub async fn play_stream(
    url: String,
    referer: String,
    host: HostLink,
    helper: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
    volume: impl Fn() -> f32 + Send + 'static,
    on_event: impl Fn(Event) + Send + Sync + 'static,
    on_progress: impl Fn(f64) + Send + 'static,
    on_ready: impl Fn() + Send + 'static,
) -> Result<(), String> {
    let mut headers = reqwest::header::HeaderMap::new();
    let ref_trimmed = referer.trim();
    if !ref_trimmed.is_empty()
        && let Ok(val) = reqwest::header::HeaderValue::from_str(ref_trimmed)
    {
        headers.insert(reqwest::header::REFERER, val);
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(3600 * 24))
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .build()
        .map_err(|e| format!("ошибка HTTP-клиента: {e}"))?;

    let on_event: Arc<dyn Fn(Event) + Send + Sync> = Arc::new(on_event);

    // Своя отметка: `cancel` ставит только плеер, по ней он отличает остановку от обрыва.
    let halt = Arc::new(AtomicBool::new(false));
    let lost = Arc::new(std::sync::Mutex::new(""));
    struct Cleanup {
        halt: Arc<AtomicBool>,
        net_task: tokio::task::JoinHandle<()>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            self.halt.store(true, Ordering::Relaxed);
            self.net_task.abort();
        }
    }

    let (byte_tx, byte_rx) = tokio::sync::mpsc::channel::<Chunk>(32);
    let (hint, metaint, maybe_aac, net_task) = if hls::is_hls_url(&url) {
        let session = hls::open_hls(&client, &url).await?;
        let mut hint = Hint::new();
        hint.with_extension(session.first_ext);
        eprintln!(
            "radio: HLS connected {} (ext={}, target={}s, segments={})",
            session.media_url,
            session.first_ext,
            session.initial_playlist.target_duration,
            session.initial_playlist.segments.len()
        );
        let net_cancel = halt.clone();
        let net_event = on_event.clone();
        let task = tokio::spawn(hls::run_hls_loop(
            client,
            session,
            byte_tx,
            net_cancel,
            net_event,
        ));
        (hint, None, true, task)
    } else {
        let mut response = open_stream(&client, &url, ref_trimmed).await?;
        let text = |name: &str| response.header(name).and_then(|v| std::str::from_utf8(v).ok()).map(str::to_string);
        let content_type = text("content-type");
        if hls::is_hls_content_type(content_type.as_deref()) {
            drop(response);
            let session = hls::open_hls(&client, &url).await?;
            let mut hint = Hint::new();
            hint.with_extension(session.first_ext);
            eprintln!(
                "radio: HLS connected {} (ext={}, target={}s)",
                session.media_url, session.first_ext, session.initial_playlist.target_duration
            );
            let task = tokio::spawn(hls::run_hls_loop(
                client,
                session,
                byte_tx,
                halt.clone(),
                on_event.clone(),
            ));
            (hint, None, true, task)
        } else {
            let metaint = text("icy-metaint")
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|&m| m > 0);
            let info = Info::from_headers(|key| response.header(key));
            if info != Info::default() {
                on_event(Event::Info(info));
            }
            let hint = hint_for(&url, content_type.as_deref());

            eprintln!(
                "radio: connected {url} (ct={}, icy-metaint={:?})",
                content_type.as_deref().unwrap_or("?"),
                metaint
            );

            let net_cancel = halt.clone();
            let net_lost = lost.clone();
            let task = tokio::spawn(async move {
                while !net_cancel.load(Ordering::Relaxed) {
                    match tokio::time::timeout(Duration::from_secs(20), response.chunk()).await {
                        Ok(Ok(Some(chunk))) => {
                            if !chunk.is_empty() && byte_tx.send(Chunk::Audio(chunk)).await.is_err() {
                                break;
                            }
                        }
                        Ok(Err(e)) => {
                            eprintln!("radio: stream read error: {e}");
                            *net_lost.lock().unwrap() = "связь со станцией прервалась";
                            break;
                        }
                        Ok(Ok(None)) => break,
                        Err(_) => {
                            eprintln!("radio: stream read timeout");
                            *net_lost.lock().unwrap() = "станция перестала присылать звук";
                            break;
                        }
                    }
                }
            });
            // Формат, который сервер назвал сам, повторно не угадываем.
            let known = ["mpeg", "mp3", "ogg", "opus", "flac", "wav"];
            let maybe_aac = content_type.as_deref().is_none_or(|ct| !known.iter().any(|k| ct.to_ascii_lowercase().contains(k)));
            (hint, metaint, maybe_aac, task)
        }
    };
    let _cleanup = Cleanup {
        halt: halt.clone(),
        net_task,
    };

    let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(24);
    let dec_cancel = halt.clone();
    let icy_event = on_event.clone();
    let media_src = ChannelMediaSource::new(byte_rx, metaint, Box::new(move |t| icy_event(Event::Track(t))));
    let dec_task = tokio::task::spawn_blocking(move || decode_thread(media_src, hint, pcm_tx, dec_cancel, on_event, maybe_aac));

    let mut output = RoomOutput::new(host);
    let mut player: Option<Aplay> = None;
    let mut stdin: Option<tokio::process::ChildStdin> = None;
    let mut current_device: Option<String> = None;
    let mut mixed = Vec::new();
    let mut gain = volume();
    let lead = Duration::from_millis(350);
    let mut next_write = Instant::now();
    let mut played_secs: f64 = 0.0;
    let mut announced = false;

    while !cancel.load(Ordering::Relaxed) {
        let Some(mut frame) = pcm_rx.recv().await else {
            break;
        };
        if !announced {
            announced = true;
            eprintln!("radio: first PCM frame ready");
            on_ready();
        }
        let target_gain = volume();
        gain = if target_gain < gain {
            target_gain
        } else {
            gain + (target_gain - gain) * 0.1
        };
        if (gain - 1.0).abs() > 0.005 {
            for sample in frame.chunks_exact_mut(2) {
                let s = i16::from_le_bytes([sample[0], sample[1]]) as f32 * gain;
                let clamped = s.round().clamp(-32767.0, 32767.0) as i16;
                sample.copy_from_slice(&clamped.to_le_bytes());
            }
        }
        if !(output.active && output.paced) {
            if let Some(deadline) = next_write.checked_sub(lead) {
                tokio::time::sleep_until(deadline.into()).await;
            }
        }
        let local = output.route(&frame).await;
        if player.is_none() || current_device != output.device {
            let _ = stdin.take();
            let _ = player.take();
            let child = output_command(helper.as_deref(), output.device.as_deref())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("не удалось запустить вывод звука: {e}"))?;
            let mut guard = Aplay(Some(child));
            stdin = Some(
                guard
                    .0
                    .as_mut()
                    .and_then(|c| c.stdin.take())
                    .ok_or("нет stdin аудиовыхода")?,
            );
            player = Some(guard);
            current_device = output.device.clone();
        }
        let mono = helper.is_some() && current_device.is_none();
        let bytes = local.as_deref().unwrap_or(&frame);
        if let Some(pipe) = stdin.as_mut() {
            let write_result = if mono {
                downmix(bytes, &mut mixed);
                tokio::time::timeout(Duration::from_secs(3), pipe.write_all(&mixed)).await
            } else {
                tokio::time::timeout(Duration::from_secs(3), pipe.write_all(bytes)).await
            };
            match write_result {
                Ok(Ok(())) => {}
                _ => return Err("ошибка записи в ALSA".into()),
            }
        }
        if output.active && output.paced {
            next_write = Instant::now();
        } else {
            next_write = next_write.max(Instant::now())
                + Duration::from_secs_f64(frame.len() as f64 / BYTES_PER_SEC);
        }
        played_secs += frame.len() as f64 / BYTES_PER_SEC;
        on_progress(played_secs);
    }

    drop(_cleanup);
    drop(stdin);
    drop(player);
    let result = dec_task.await;
    let lost = *lost.lock().unwrap();
    if !lost.is_empty() {
        return Err(lost.into());
    }
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Ok(()),
    }
}
