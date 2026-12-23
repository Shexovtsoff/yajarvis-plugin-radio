//! Lightweight HLS (.m3u8) live-audio fetcher for AAC/MP3 segments.
//! Supports master playlists (preferring AAC-LC `mp4a.40.2`), `#EXT-X-DATERANGE`
//! track titles (`X-ARTIST` / `X-TITLE`), raw ADTS `.aac` segments (stripping
//! leading ID3v2 tags as used by some Icecast/HLS CDNs), and MPEG-TS (`.ts`) segments
//! carrying ADTS AAC (`0x0F`) or MPEG audio/MP3 (`0x03`/`0x04`).
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use url::Url;

const MAX_SEEN_SEGMENTS: usize = 64;

#[derive(Debug, PartialEq)]
pub struct MediaPlaylist {
    pub target_duration: u64,
    pub segments: Vec<String>,
    pub title: Option<String>,
    pub encrypted: bool,
}

pub fn is_hls_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    path.ends_with(".m3u8")
}

pub fn is_hls_content_type(ct: Option<&str>) -> bool {
    ct.is_some_and(|c| c.to_ascii_lowercase().contains("mpegurl"))
}

pub fn is_master_playlist(body: &str) -> bool {
    body.lines()
        .any(|l| l.trim_start().starts_with("#EXT-X-STREAM-INF:"))
}

fn resolve_url(base: &str, raw: &str) -> Option<String> {
    if let Ok(base_url) = Url::parse(base) {
        base_url.join(raw.trim()).ok().map(|u| u.to_string())
    } else {
        Some(raw.trim().to_string())
    }
}

fn attr_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn attr_num(line: &str, key: &str) -> u64 {
    let needle = format!("{key}=");
    let Some(start) = line.find(&needle) else {
        return 0;
    };
    let rest = &line[start + needle.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().unwrap_or(0)
}

/// Picks the best variant URL (and optional codec extension hint) from an HLS master playlist.
/// Prefers AAC-LC (`mp4a.40.2`) and highest bandwidth so `symphonia` decodes cleanly.
#[cfg(test)]
pub fn pick_variant_playlist(body: &str, base_url: &str) -> Option<String> {
    pick_variant_with_ext(body, base_url).map(|(u, _)| u)
}

fn codec_ext_from_codecs(codecs: &str) -> Option<&'static str> {
    let low = codecs.to_ascii_lowercase();
    if low.contains("mp4a.40.34") || low.contains("mp3") {
        Some("mp3")
    } else if low.contains("mp4a") {
        Some("aac")
    } else {
        None
    }
}

fn pick_variant_with_ext(body: &str, base_url: &str) -> Option<(String, Option<&'static str>)> {
    let mut pending_inf: Option<&str> = None;
    let mut best: Option<(bool, u64, String, Option<&'static str>)> = None;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-STREAM-INF:") {
            pending_inf = Some(line);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(inf) = pending_inf.take() {
            let codecs_raw = attr_value(inf, "CODECS").unwrap_or("");
            let codecs = codecs_raw.to_ascii_lowercase();
            let is_aac_lc = codecs.contains("mp4a.40.2") && !codecs.contains("mp4a.40.29");
            let bw = attr_num(inf, "BANDWIDTH");
            if let Some(url) = resolve_url(base_url, line) {
                let ext = codec_ext_from_codecs(codecs_raw);
                let candidate = (is_aac_lc, bw, url, ext);
                if best
                    .as_ref()
                    .is_none_or(|b| (candidate.0, candidate.1) > (b.0, b.1))
                {
                    best = Some(candidate);
                }
            }
        }
    }
    best.map(|(_, _, u, ext)| (u, ext))
}

pub fn parse_media_playlist(body: &str, base_url: &str) -> MediaPlaylist {
    let mut target_duration = 6u64;
    let mut segments = Vec::new();
    let mut title: Option<String> = None;
    let mut encrypted = false;

    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(d) = rest.trim().parse::<u64>() {
                target_duration = d.clamp(2, 20);
            }
        } else if line.starts_with("#EXT-X-KEY:") {
            let upper = line.to_ascii_uppercase();
            if !upper.contains("METHOD=NONE") {
                encrypted = true;
            }
        } else if line.starts_with("#EXT-X-DATERANGE:") {
            let artist = attr_value(line, "X-ARTIST").map(str::trim).unwrap_or("");
            let song = attr_value(line, "X-TITLE").map(str::trim).unwrap_or("");
            let combined = match (artist.is_empty(), song.is_empty()) {
                (false, false) => Some(format!("{artist} — {song}")),
                (false, true) => Some(artist.to_string()),
                (true, false) => Some(song.to_string()),
                (true, true) => None,
            };
            if combined.is_some() {
                title = combined;
            }
        } else if !line.starts_with('#') {
            if let Some(seg) = resolve_url(base_url, line) {
                segments.push(seg);
            }
        }
    }

    MediaPlaylist {
        target_duration,
        segments,
        title,
        encrypted,
    }
}

/// Strips one or more leading ID3v2 tags (e.g. Apple timestamp PRIV frames)
/// from raw ADTS `.aac` HLS segments before feeding bytes to `symphonia`.
pub fn strip_id3_prefix(mut data: &[u8]) -> &[u8] {
    while data.len() >= 10 && &data[..3] == b"ID3" {
        let flags = data[5];
        let size = (usize::from(data[6] & 0x7f) << 21)
            | (usize::from(data[7] & 0x7f) << 14)
            | (usize::from(data[8] & 0x7f) << 7)
            | usize::from(data[9] & 0x7f);
        let footer = if flags & 0x10 != 0 { 10 } else { 0 };
        let total = 10 + size + footer;
        if total >= data.len() {
            return &[];
        }
        data = &data[total..];
    }
    data
}

pub fn looks_like_mpeg_ts(data: &[u8]) -> bool {
    data.len() >= 376 && data[0] == 0x47 && data[188] == 0x47
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsAudioCodec {
    Aac,
    Mp3,
}

/// Minimal MPEG-TS demuxer for HLS live radio segments.
/// Parses PAT (`0x0000`) and PMT tables to locate the first ADTS AAC (`0x0F`)
/// or MPEG-1/2 Audio/MP3 (`0x03`/`0x04`) elementary PID and extracts raw PES payload bytes.
#[derive(Default)]
pub struct TsDemuxer {
    pmt_pid: Option<u16>,
    audio_pid: Option<u16>,
    audio_codec: Option<TsAudioCodec>,
}

impl TsDemuxer {
    pub fn codec(&self) -> Option<TsAudioCodec> {
        self.audio_codec
    }

    /// Extracts raw audio elementary-stream bytes (ADTS AAC or MP3) from one MPEG-TS segment.
    pub fn extract_audio(&mut self, data: &[u8]) -> Vec<u8> {
        const TS_PKT_LEN: usize = 188;
        let mut out = Vec::new();
        let mut pos = match find_ts_sync(data) {
            Some(p) => p,
            None => return out,
        };
        let mut in_pes = false;
        let mut pes_hdr_skip = 0usize;
        let mut pes_remaining: Option<usize> = None;

        while pos + TS_PKT_LEN <= data.len() {
            if data[pos] != 0x47 {
                match find_ts_sync(&data[pos..]) {
                    Some(rel) => {
                        pos += rel;
                        continue;
                    }
                    None => break,
                }
            }
            let pkt = &data[pos..pos + TS_PKT_LEN];
            pos += TS_PKT_LEN;

            // Skip corrupted or scrambled packets.
            if pkt[1] & 0x80 != 0 || pkt[3] & 0xC0 != 0 {
                continue;
            }
            let pusi = (pkt[1] & 0x40) != 0;
            let pid = (u16::from(pkt[1] & 0x1F) << 8) | u16::from(pkt[2]);
            let afc = (pkt[3] >> 4) & 0x03;
            if afc & 0x01 == 0 {
                continue;
            }
            let payload_start = if afc & 0x02 != 0 {
                5usize + usize::from(pkt[4])
            } else {
                4usize
            };
            if payload_start >= TS_PKT_LEN {
                continue;
            }
            let payload = &pkt[payload_start..];

            if pid == 0 {
                if pusi {
                    self.parse_pat(payload);
                }
                continue;
            }
            if Some(pid) == self.pmt_pid {
                if pusi {
                    self.parse_pmt(payload);
                }
                continue;
            }
            if Some(pid) != self.audio_pid {
                continue;
            }

            let mut chunk = payload;
            if pusi {
                in_pes = false;
                pes_hdr_skip = 0;
                pes_remaining = None;
                if chunk.len() >= 9
                    && chunk[0] == 0x00
                    && chunk[1] == 0x00
                    && chunk[2] == 0x01
                    && (0xC0..=0xDF).contains(&chunk[3])
                {
                    let pes_pkt_len =
                        usize::from(u16::from_be_bytes([chunk[4], chunk[5]]));
                    let hdr_data_len = usize::from(chunk[8]);
                    let total_hdr = 9 + hdr_data_len;
                    in_pes = true;
                    pes_remaining = if pes_pkt_len == 0 {
                        None
                    } else {
                        Some(pes_pkt_len.saturating_sub(3 + hdr_data_len))
                    };
                    if total_hdr <= chunk.len() {
                        chunk = &chunk[total_hdr..];
                    } else {
                        pes_hdr_skip = total_hdr - chunk.len();
                        chunk = &[];
                    }
                } else {
                    continue;
                }
            }
            if !in_pes || chunk.is_empty() {
                continue;
            }
            if pes_hdr_skip > 0 {
                let skip = pes_hdr_skip.min(chunk.len());
                pes_hdr_skip -= skip;
                chunk = &chunk[skip..];
                if chunk.is_empty() {
                    continue;
                }
            }
            if let Some(rem) = pes_remaining.as_mut() {
                let take = (*rem).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
                *rem -= take;
                if *rem == 0 {
                    in_pes = false;
                }
            } else {
                out.extend_from_slice(chunk);
            }
        }
        out
    }

    fn parse_pat(&mut self, payload: &[u8]) {
        let Some(sec) = psi_section(payload, 0x00) else {
            return;
        };
        let sec_len = (usize::from(sec[1] & 0x0F) << 8) | usize::from(sec[2]);
        let end = (3 + sec_len).saturating_sub(4).min(sec.len());
        let mut i = 8usize;
        while i + 4 <= end {
            let program_num = u16::from_be_bytes([sec[i], sec[i + 1]]);
            let pid = (u16::from(sec[i + 2] & 0x1F) << 8) | u16::from(sec[i + 3]);
            if program_num != 0 {
                self.pmt_pid = Some(pid);
                return;
            }
            i += 4;
        }
    }

    fn parse_pmt(&mut self, payload: &[u8]) {
        let Some(sec) = psi_section(payload, 0x02) else {
            return;
        };
        if sec.len() < 12 {
            return;
        }
        let sec_len = (usize::from(sec[1] & 0x0F) << 8) | usize::from(sec[2]);
        let end = (3 + sec_len).saturating_sub(4).min(sec.len());
        let prog_info_len = (usize::from(sec[10] & 0x0F) << 8) | usize::from(sec[11]);
        let mut i = 12 + prog_info_len;
        while i + 5 <= end {
            let stream_type = sec[i];
            let elem_pid = (u16::from(sec[i + 1] & 0x1F) << 8) | u16::from(sec[i + 2]);
            let es_info_len = (usize::from(sec[i + 3] & 0x0F) << 8) | usize::from(sec[i + 4]);
            let codec = match stream_type {
                0x0F => Some(TsAudioCodec::Aac),
                0x03 | 0x04 => Some(TsAudioCodec::Mp3),
                _ => None,
            };
            if let Some(c) = codec {
                self.audio_pid = Some(elem_pid);
                self.audio_codec = Some(c);
                return;
            }
            i += 5 + es_info_len;
        }
    }
}

fn find_ts_sync(data: &[u8]) -> Option<usize> {
    if data.len() < 188 {
        return None;
    }
    let limit = data.len() - 188;
    for i in 0..=limit {
        if data[i] != 0x47 {
            continue;
        }
        if i + 376 < data.len() {
            if data[i + 188] == 0x47 && data[i + 376] == 0x47 {
                return Some(i);
            }
        } else if i + 188 < data.len() {
            if data[i + 188] == 0x47 {
                return Some(i);
            }
        } else {
            return Some(i);
        }
    }
    None
}

fn psi_section<'a>(payload: &'a [u8], expected_table_id: u8) -> Option<&'a [u8]> {
    let ptr = usize::from(*payload.first()?);
    let sec = payload.get(1 + ptr..)?;
    if sec.len() < 8 || sec[0] != expected_table_id {
        return None;
    }
    Some(sec)
}

fn seg_hint_ext(url: &str, ct: Option<&str>) -> &'static str {
    let low_ct = ct.unwrap_or("").to_ascii_lowercase();
    if low_ct.contains("mpeg") || low_ct.contains("mp3") {
        return "mp3";
    }
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".mp3") {
        "mp3"
    } else if path.ends_with(".ts") {
        "ts"
    } else {
        "aac"
    }
}

pub struct HlsSession {
    pub media_url: String,
    pub first_ext: &'static str,
    pub initial_playlist: MediaPlaylist,
}

/// Fetches an HLS URL, resolving a master playlist if necessary.
pub async fn open_hls(client: &reqwest::Client, url: &str) -> Result<HlsSession, String> {
    let mut current = url.to_string();
    let mut body = fetch_text(client, &current).await?;
    let mut codec_ext: Option<&'static str> = None;
    for _ in 0..3 {
        if !is_master_playlist(&body) {
            break;
        }
        let (next, ext) = pick_variant_with_ext(&body, &current)
            .ok_or("HLS master-плейлист не содержит поддерживаемых вариантов")?;
        if ext.is_some() {
            codec_ext = ext;
        }
        current = next;
        body = fetch_text(client, &current).await?;
    }
    if is_master_playlist(&body) {
        return Err("слишком глубокая вложенность HLS-плейлиста".into());
    }
    let playlist = parse_media_playlist(&body, &current);
    if playlist.encrypted {
        return Err("шифрованные HLS-потоки (#EXT-X-KEY) не поддерживаются".into());
    }
    if playlist.segments.is_empty() {
        return Err("HLS-плейлист не содержит аудиосегментов".into());
    }
    let seg_ext = seg_hint_ext(&playlist.segments[0], None);
    let first_ext = if seg_ext == "ts" {
        codec_ext.unwrap_or("aac")
    } else {
        seg_ext
    };
    Ok(HlsSession {
        media_url: current,
        first_ext,
        initial_playlist: playlist,
    })
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("не удалось загрузить HLS-плейлист: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HLS-плейлист вернул HTTP {}", resp.status().as_u16()));
    }
    resp.text()
        .await
        .map_err(|e| format!("ошибка чтения HLS-плейлиста: {e}"))
}

pub async fn run_hls_loop(
    client: reqwest::Client,
    session: HlsSession,
    byte_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    on_title: Arc<dyn Fn(String) + Send + Sync>,
) {
    let media_url = session.media_url;
    let mut playlist = session.initial_playlist;
    let mut seen: VecDeque<String> = VecDeque::with_capacity(MAX_SEEN_SEGMENTS);
    let mut last_title = String::new();
    let mut first_poll = true;
    let mut ts_demuxer = TsDemuxer::default();
    let mut logged_ts_codec = false;

    while !cancel.load(Ordering::Relaxed) {
        if let Some(ref t) = playlist.title
            && !t.is_empty()
            && *t != last_title
        {
            last_title = t.clone();
            on_title(t.clone());
        }

        let start_idx = if first_poll && playlist.segments.len() > 2 {
            playlist.segments.len() - 2
        } else {
            0
        };
        first_poll = false;

        for seg_url in playlist.segments.iter().skip(start_idx) {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            if seen.contains(seg_url) {
                continue;
            }
            if seen.len() >= MAX_SEEN_SEGMENTS {
                seen.pop_front();
            }
            seen.push_back(seg_url.clone());

            let resp = match tokio::time::timeout(
                Duration::from_secs(10),
                client.get(seg_url).send(),
            )
            .await
            {
                Ok(Ok(r)) if r.status().is_success() => r,
                Ok(Ok(r)) => {
                    eprintln!("radio: HLS segment HTTP {}", r.status().as_u16());
                    continue;
                }
                Ok(Err(e)) => {
                    eprintln!("radio: HLS segment error: {e}");
                    continue;
                }
                Err(_) => {
                    eprintln!("radio: HLS segment timeout");
                    continue;
                }
            };
            let bytes = match tokio::time::timeout(Duration::from_secs(10), resp.bytes()).await {
                Ok(Ok(b)) => b,
                _ => continue,
            };
            let payload = strip_id3_prefix(&bytes);
            if payload.is_empty() {
                continue;
            }
            let audio_bytes = if looks_like_mpeg_ts(payload) {
                let extracted = ts_demuxer.extract_audio(payload);
                if extracted.is_empty() {
                    if ts_demuxer.codec().is_none() {
                        eprintln!("radio: HLS MPEG-TS segment has no supported AAC/MP3 audio PID");
                        return;
                    }
                    continue;
                }
                if !logged_ts_codec {
                    logged_ts_codec = true;
                    eprintln!(
                        "radio: HLS MPEG-TS demux active (codec={:?}, bytes={})",
                        ts_demuxer.codec(),
                        extracted.len()
                    );
                }
                extracted
            } else {
                payload.to_vec()
            };
            if byte_tx.send(audio_bytes).await.is_err() {
                return;
            }
        }

        let sleep_ms = (playlist.target_duration.max(2) * 500).clamp(1000, 5000);
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        match fetch_text(&client, &media_url).await {
            Ok(body) => {
                let next = parse_media_playlist(&body, &media_url);
                if next.encrypted {
                    eprintln!("radio: HLS stream switched to encrypted");
                    return;
                }
                if !next.segments.is_empty() {
                    playlist = next;
                }
            }
            Err(e) => {
                eprintln!("radio: HLS refresh error: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_aac_lc_variant_from_master() {
        let master = "\
#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=65945,CODECS=\"mp4a.40.5\"
64/playlist.m3u8?hlssid=abc
#EXT-X-STREAM-INF:BANDWIDTH=129945,CODECS=\"mp4a.40.2\"
128/playlist.m3u8?hlssid=abc
#EXT-X-STREAM-INF:BANDWIDTH=33945,CODECS=\"mp4a.40.29\"
32/playlist.m3u8?hlssid=abc
";
        assert_eq!(
            pick_variant_playlist(master, "https://cdn.example.com/station/playlist.m3u8"),
            Some("https://cdn.example.com/station/128/playlist.m3u8?hlssid=abc".to_string())
        );
    }

    #[test]
    fn parses_media_playlist_and_daterange() {
        let body = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:6
#EXT-X-DATERANGE:ID=\"1\",CLASS=\"com.example.meta\",X-ARTIST=\"Artist One & Artist Two\",X-TITLE=\"Example Track\"
#EXTINF:5.99,
l0_a.aac
#EXTINF:5.99,
l0_b.aac
";
        let pl = parse_media_playlist(body, "https://cdn.example.com/station/128/playlist.m3u8");
        assert_eq!(pl.target_duration, 6);
        assert!(!pl.encrypted);
        assert_eq!(pl.title.as_deref(), Some("Artist One & Artist Two — Example Track"));
        assert_eq!(
            pl.segments,
            vec![
                "https://cdn.example.com/station/128/l0_a.aac",
                "https://cdn.example.com/station/128/l0_b.aac",
            ]
        );
    }

    #[test]
    fn rejects_encrypted_playlist() {
        let body = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.key\"\n#EXTINF:6,\nseg.aac\n";
        assert!(parse_media_playlist(body, "https://example.com/a.m3u8").encrypted);
    }

    #[test]
    fn strips_id3v2_prefix_from_aac_segment() {
        let mut raw = vec![b'I', b'D', b'3', 4, 0, 0, 0, 0, 0, 4];
        raw.extend_from_slice(&[1, 2, 3, 4]);
        raw.extend_from_slice(&[0xff, 0xf1, 0x50, 0x80]); // ADTS sync
        assert_eq!(strip_id3_prefix(&raw), &[0xff, 0xf1, 0x50, 0x80]);
    }

    fn make_ts_pkt(pid: u16, pusi: bool, payload: &[u8]) -> [u8; 188] {
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = (if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        let max_payload = 184;
        if payload.len() >= max_payload {
            pkt[3] = 0x10; // payload only
            pkt[4..188].copy_from_slice(&payload[..max_payload]);
        } else {
            let afl = max_payload - 1 - payload.len();
            pkt[3] = 0x30; // adaptation + payload
            pkt[4] = afl as u8;
            if afl > 0 {
                pkt[5] = 0x00; // adaptation flags
            }
            let start = 5 + afl;
            pkt[start..start + payload.len()].copy_from_slice(payload);
        }
        pkt
    }

    fn make_audio_ts_segment(stream_type: u8, audio_data: &[u8]) -> Vec<u8> {
        // PAT: program 1 -> PMT PID 0x0100
        let pat_sec: [u8; 16] = [
            0x00, 0x00, 0xB0, 0x0D, // pointer=0, table_id=0, section_len=13
            0x00, 0x01, 0xC1, 0x00, 0x00,
            0x00, 0x01, 0xE1, 0x00, // prog=1, pmt_pid=0x0100
            0x00, 0x00, 0x00,       // partial placeholder (CRC ignored by parser)
        ];
        // section_len = 13 -> total = 16 bytes -> end = 12 (includes entry at 8..12)
        let mut pat_payload = pat_sec.to_vec();
        pat_payload.push(0x00);

        // PMT: stream_type -> elem_pid 0x0101
        let pmt_payload: Vec<u8> = vec![
            0x00, // pointer_field
            0x02, 0xB0, 0x12, // table_id=2, section_len=18
            0x00, 0x01, 0xC1, 0x00, 0x00,
            0xE1, 0x01, // PCR PID
            0xF0, 0x00, // program_info_len = 0
            stream_type, 0xE1, 0x01, 0xF0, 0x00, // ES entry
            0x00, 0x00, 0x00, 0x00, // CRC placeholder
        ];

        let mut seg = Vec::new();
        seg.extend_from_slice(&make_ts_pkt(0x0000, true, &pat_payload));
        seg.extend_from_slice(&make_ts_pkt(0x0100, true, &pmt_payload));

        // Build PES packet with 5-byte PTS
        let pes_len = 3 + 5 + audio_data.len();
        let mut pes = vec![
            0x00, 0x00, 0x01, 0xC0,
            (pes_len >> 8) as u8, (pes_len & 0xFF) as u8,
            0x84, 0x80, 0x05,
            0x21, 0x00, 0x01, 0x00, 0x01,
        ];
        pes.extend_from_slice(audio_data);
        let mut first = true;
        for chunk in pes.chunks(184) {
            seg.extend_from_slice(&make_ts_pkt(0x0101, first, chunk));
            first = false;
        }
        seg
    }

    #[test]
    fn demuxes_adts_aac_from_mpeg_ts_segment() {
        let mut audio = vec![0xFF, 0xF1, 0x50, 0x80, 0x21, 0xC1];
        audio.extend(std::iter::repeat_n(0xAB, 300)); // spans multiple TS packets
        let seg = make_audio_ts_segment(0x0F, &audio);
        assert!(looks_like_mpeg_ts(&seg));

        let mut demux = TsDemuxer::default();
        let extracted = demux.extract_audio(&seg);
        assert_eq!(demux.codec(), Some(TsAudioCodec::Aac));
        assert_eq!(extracted, audio);
    }

    #[test]
    fn demuxes_mp3_from_mpeg_ts_segment() {
        let audio = vec![0xFF, 0xFB, 0x90, 0x64, 0x11, 0x22, 0x33, 0x44];
        let seg = make_audio_ts_segment(0x03, &audio);
        let mut demux = TsDemuxer::default();
        let extracted = demux.extract_audio(&seg);
        assert_eq!(demux.codec(), Some(TsAudioCodec::Mp3));
        assert_eq!(extracted, audio);
    }

    #[test]
    fn finds_variant_codec_hint() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100400,CODECS=\"mp4a.40.2\"\nplaylist.m3u8\n";
        let (u, ext) = pick_variant_with_ext(master, "https://cdn.example.com/live/96/playlist.m3u8").unwrap();
        assert_eq!(u, "https://cdn.example.com/live/96/playlist.m3u8");
        assert_eq!(ext, Some("aac"));
    }

    #[tokio::test]
    async fn local_mock_hls_requires_referer_header_and_serves_ts() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let ts_seg = make_audio_ts_segment(0x0F, &[0xFF, 0xF1, 0x50, 0x80, 0x21, 0xC1, 0xAA, 0xBB]);

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept() else { break };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if !req.contains("referer: https://example.com/") {
                    let _ = sock.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                match path {
                    "/master.m3u8" => {
                        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=96000,CODECS=\"mp4a.40.2\"\n/media.m3u8\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes());
                    }
                    "/media.m3u8" => {
                        let body = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\n/seg0.ts\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes());
                    }
                    "/seg0.ts" => {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ts_seg.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes());
                        let _ = sock.write_all(&ts_seg);
                    }
                    _ => {
                        let _ = sock.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            }
        });

        // Without Referer -> server returns 404.
        let no_ref = reqwest::Client::new();
        assert!(open_hls(&no_ref, &format!("{base}/master.m3u8")).await.is_err());

        // With Referer -> master -> media -> TS segment succeeds.
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::REFERER,
            reqwest::header::HeaderValue::from_static("https://example.com/"),
        );
        let with_ref = reqwest::Client::builder().default_headers(headers).build().unwrap();
        let session = open_hls(&with_ref, &format!("{base}/master.m3u8")).await.unwrap();
        assert_eq!(session.first_ext, "aac");
        assert!(session.media_url.ends_with("/media.m3u8"));

        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let cancel = Arc::new(AtomicBool::new(false));
        let loop_cancel = cancel.clone();
        let loop_task = tokio::spawn(run_hls_loop(
            with_ref,
            session,
            tx,
            loop_cancel,
            Arc::new(|_| {}),
        ));
        let extracted = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        cancel.store(true, Ordering::Relaxed);
        loop_task.abort();
        assert_eq!(extracted, &[0xFF, 0xF1, 0x50, 0x80, 0x21, 0xC1, 0xAA, 0xBB]);
        let _ = server.join();
    }
}
