//! HTTP streaming -> symphonia decode (MP3/AAC/Ogg/FLAC/WAV) -> 48 kHz stereo S16_LE
//! -> `music.pcm` RPC routing (multiroom, stereo pair, Room EQ, Bluetooth A2DP) -> aplay/mini1-pcm.
use crate::hls;
use crate::icy::ChannelMediaSource;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use futures_util::StreamExt;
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
    codecs::{CODEC_TYPE_NULL, DecoderOptions},
    formats::FormatOptions,
    io::MediaSourceStream,
    meta::MetadataOptions,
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

fn decode_thread(
    source: ChannelMediaSource,
    hint: Hint,
    pcm_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("не удалось распознать формат потока: {e}"))?;

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("в потоке нет аудиодорожки")?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("не удалось создать декодер: {e}"))?;
    eprintln!(
        "radio: decoder ready codec={:?} rate={:?} ch={:?}",
        track.codec_params.codec,
        track.codec_params.sample_rate,
        track.codec_params.channels.map(|c| c.count())
    );

    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut out_bytes = Vec::with_capacity(FRAME_BYTES);
    let mut src_pos: f64 = 0.0;
    let mut last_l: f32 = 0.0;
    let mut last_r: f32 = 0.0;
    let mut have_prev = false;

    while !cancel.load(Ordering::Relaxed) {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::ResetRequired) => {
                decoder.reset();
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

        let step = src_rate / OUT_RATE as f64;
        let mut cursor = src_pos;
        while (cursor as usize) < frames {
            let i0 = cursor as usize;
            let frac = (cursor - i0 as f64) as f32;
            let l0 = samples[i0 * ch];
            let r0 = if ch > 1 { samples[i0 * ch + 1] } else { l0 };
            let (l, r) = if i0 == 0 && have_prev {
                (last_l + (l0 - last_l) * frac, last_r + (r0 - last_r) * frac)
            } else if i0 + 1 < frames {
                let l1 = samples[(i0 + 1) * ch];
                let r1 = if ch > 1 { samples[(i0 + 1) * ch + 1] } else { l1 };
                (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
            } else {
                (l0, r0)
            };
            let sl = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let sr = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out_bytes.extend_from_slice(&sl.to_le_bytes());
            out_bytes.extend_from_slice(&sr.to_le_bytes());
            if out_bytes.len() == FRAME_BYTES {
                let frame = std::mem::replace(&mut out_bytes, Vec::with_capacity(FRAME_BYTES));
                if pcm_tx.blocking_send(frame).is_err() {
                    return Ok(());
                }
            }
            cursor += step;
        }
        src_pos = cursor - frames as f64;
        last_l = samples[(frames - 1) * ch];
        last_r = if ch > 1 {
            samples[(frames - 1) * ch + 1]
        } else {
            last_l
        };
        have_prev = true;
    }
    Ok(())
}

pub async fn play_stream(
    url: String,
    referer: String,
    host: HostLink,
    helper: Option<PathBuf>,
    cancel: Arc<AtomicBool>,
    volume: impl Fn() -> f32 + Send + 'static,
    on_title: impl Fn(String) + Send + Sync + 'static,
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

    let on_title: Arc<dyn Fn(String) + Send + Sync> = Arc::new(on_title);

    struct Cleanup {
        cancel: Arc<AtomicBool>,
        net_task: tokio::task::JoinHandle<()>,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            self.cancel.store(true, Ordering::Relaxed);
            self.net_task.abort();
        }
    }

    let (byte_tx, byte_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
    let (hint, metaint, net_task) = if hls::is_hls_url(&url) {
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
        let net_cancel = cancel.clone();
        let net_title = on_title.clone();
        let task = tokio::spawn(hls::run_hls_loop(
            client,
            session,
            byte_tx,
            net_cancel,
            net_title,
        ));
        (hint, None, task)
    } else {
        let response = client
            .get(&url)
            .header("Icy-MetaData", "1")
            .send()
            .await
            .map_err(|e| format!("не удалось подключиться к потоку: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("сервер вернул HTTP {}", response.status().as_u16()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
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
                cancel.clone(),
                on_title.clone(),
            ));
            (hint, None, task)
        } else {
            let metaint = response
                .headers()
                .get("icy-metaint")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<usize>().ok())
                .filter(|&m| m > 0);
            let hint = hint_for(&url, content_type.as_deref());

            eprintln!(
                "radio: connected {url} (ct={}, icy-metaint={:?})",
                content_type.as_deref().unwrap_or("?"),
                metaint
            );

            let net_cancel = cancel.clone();
            let task = tokio::spawn(async move {
                let mut stream = response.bytes_stream();
                while !net_cancel.load(Ordering::Relaxed) {
                    match tokio::time::timeout(Duration::from_secs(20), stream.next()).await {
                        Ok(Some(Ok(chunk))) => {
                            if !chunk.is_empty() && byte_tx.send(chunk.to_vec()).await.is_err() {
                                break;
                            }
                        }
                        Ok(Some(Err(e))) => {
                            eprintln!("radio: stream read error: {e}");
                            break;
                        }
                        Ok(None) => break,
                        Err(_) => {
                            eprintln!("radio: stream read timeout");
                            break;
                        }
                    }
                }
            });
            (hint, metaint, task)
        }
    };
    let _cleanup = Cleanup {
        cancel: cancel.clone(),
        net_task,
    };

    let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(24);
    let dec_cancel = cancel.clone();
    let icy_title = on_title.clone();
    let media_src = ChannelMediaSource::new(byte_rx, metaint, Box::new(move |t| icy_title(t)));
    let dec_task = tokio::task::spawn_blocking(move || decode_thread(media_src, hint, pcm_tx, dec_cancel));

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
    match dec_task.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Ok(()),
    }
}
