//! Потоковый AAC (ADTS): LC и AAC+ (HE-AAC v1/v2). Symphonia не умеет AAC+ и не узнаёт поток
//! с заголовками MPEG-2 AAC, поэтому такие потоки декодируем отдельно. M4A остаётся за Symphonia.
use crate::{icy::ChannelMediaSource, player::Speaker};
use rusty_aac::{AacDecoder, AdtsHeader, is_adts, parse_adts};
use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
};
use symphonia::core::io::MediaSource;

/// Столько хватает, чтобы увидеть несколько кадров подряд.
const PEEK: usize = 8 << 10;
/// Кадров подряд, чтобы не принять за заголовок случайные байты.
const CHAIN: usize = 3;

/// Поток, начало которого уже прочитали.
pub struct Peeked {
    head: Vec<u8>,
    at: usize,
    source: ChannelMediaSource,
}

impl Read for Peeked {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at < self.head.len() {
            let n = out.len().min(self.head.len() - self.at);
            out[..n].copy_from_slice(&self.head[self.at..self.at + n]);
            self.at += n;
            return Ok(n);
        }
        self.source.read(out)
    }
}

impl Seek for Peeked {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "live radio stream is not seekable"))
    }
}

impl MediaSource for Peeked {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[derive(Debug, PartialEq)]
enum Look {
    More,
    Adts,
    Other,
}

fn header(data: &[u8]) -> Option<AdtsHeader> {
    parse_adts(data).ok().filter(|h| h.frame_length > h.header_len)
}

fn look(data: &[u8]) -> Look {
    if data.len() < 4 {
        return Look::More;
    }
    if [&b"OggS"[..], b"fLaC", b"RIFF", b"\x1aE\xdf\xa3"].iter().any(|magic| data.starts_with(magic)) || data[4..].starts_with(b"ftyp") {
        return Look::Other;
    }
    'start: for start in 0..data.len() {
        let Some(first) = header(&data[start..]) else { continue };
        let mut at = start;
        for _ in 0..CHAIN {
            // Дальше данных ещё нет: может, повезёт с другого места.
            let Some(next) = data.get(at..).filter(|rest| rest.len() >= 7) else { continue 'start };
            match header(next) {
                Some(h) if (h.sample_rate, h.channels) == (first.sample_rate, first.channels) => at += h.frame_length,
                _ => continue 'start,
            }
        }
        return Look::Adts;
    }
    Look::More
}

/// Посмотреть на начало потока: `true` — это AAC в кадрах ADTS.
pub fn peek(mut source: ChannelMediaSource) -> (Peeked, bool) {
    let mut head = Vec::new();
    let mut part = [0; 1024];
    let adts = loop {
        match look(&head) {
            Look::Adts => break true,
            Look::Other => break false,
            Look::More if head.len() >= PEEK => break false,
            Look::More => {}
        }
        match source.read(&mut part) {
            Ok(n) if n > 0 => head.extend_from_slice(&part[..n]),
            _ => break false,
        }
    };
    (Peeked { head, at: 0, source }, adts)
}

/// Декодировать поток до конца или отмены. `on_codec` узнаёт название формата.
pub fn play(mut input: impl Read, cancel: &AtomicBool, speaker: &mut Speaker, on_codec: impl Fn(&str)) {
    let mut decoder = AacDecoder::new();
    let mut codec = "";
    let (mut data, mut part) = (Vec::new(), [0; 4096]);
    while !cancel.load(Ordering::Relaxed) {
        let mut at = 0;
        while let Some(rest) = data.get(at..).filter(|rest| rest.len() >= 7) {
            let Some(head) = header(rest) else {
                // Сбились: ищем следующий заголовок.
                at += 1 + rest[1..].windows(2).position(is_adts).unwrap_or(rest.len() - 2);
                continue;
            };
            let Some(frame) = rest.get(..head.frame_length) else { break };
            match decoder.decode(frame, None) {
                Ok(pcm) => {
                    // AAC+ звучит вдвое выше частоты, записанной в заголовке.
                    let now = if pcm.sample_rate > head.sample_rate { "AAC+" } else { "AAC" };
                    if codec != now {
                        codec = now;
                        eprintln!("radio: decoder ready codec={codec} rate={} ch={}", pcm.sample_rate, pcm.channels);
                        on_codec(codec);
                    }
                    if !speaker.play(&pcm.samples, usize::from(pcm.channels), f64::from(pcm.sample_rate)) {
                        return;
                    }
                    at += head.frame_length;
                }
                // Кадр испорчен или это был не заголовок.
                Err(_) if header(&rest[head.frame_length..]).is_some() => at += head.frame_length,
                Err(_) => at += 1,
            }
        }
        data.drain(..at);
        match input.read(&mut part) {
            Ok(n) if n > 0 => data.extend_from_slice(&part[..n]),
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icy::Chunk;
    use rusty_aac::{AacEncoder, AacEncoderConfig, write_adts_header};

    /// Тон 440 Гц в кадрах ADTS.
    fn tone(rate: u32, seconds: f32) -> Vec<u8> {
        let pcm: Vec<f32> = (0..(rate as f32 * seconds) as usize).flat_map(|i| [(i as f32 * 440. * std::f32::consts::TAU / rate as f32).sin() * 0.5; 2]).collect();
        let mut encoder = AacEncoder::new(AacEncoderConfig { bitrate_bps: 48_000, ..AacEncoderConfig::default() });
        encoder.push_pcm(&pcm, 2, rate).unwrap();
        encoder.finish();
        let mut out = Vec::new();
        while let Ok(packet) = encoder.next_packet() {
            out.extend(write_adts_header(&AdtsHeader { object_type: 2, sample_rate: rate, channels: 2, frame_length: 7 + packet.data.len(), header_len: 7 }));
            out.extend(packet.data);
        }
        out
    }

    #[test]
    fn finds_adts_from_any_place() {
        let (low, full) = (tone(22_050, 0.5), tone(44_100, 0.5));
        assert_eq!((look(&low), look(&full)), (Look::Adts, Look::Adts));
        // Станция отдаёт поток с середины кадра.
        assert_eq!(look(&low[100..]), Look::Adts);
        // Ложный заголовок с длинным кадром впереди не мешает найти настоящие.
        assert_eq!(look(&[&[0xFF, 0xF1, 0x50, 0x83, 0xFF, 0xFF, 0xFC][..], &full[..3000]].concat()), Look::Adts);
        assert_eq!((look(&low[..40]), look(b"")), (Look::More, Look::More));
        for other in [&b"OggS\0\x02"[..], b"fLaC\0\0\0\x22", b"RIFF....WAVE", b"\0\0\0\x20ftypM4A "] {
            assert_eq!(look(other), Look::Other);
        }
        assert_eq!(look(&[0xFF, 0xFB, 0x90, 0x64].repeat(3000)), Look::More, "MP3 за AAC не принимаем");
    }

    #[test]
    fn plays_from_the_middle_and_through_garbage() {
        middle(tone(22_050, 1.0));
    }

    /// Так вещает часть станций Radio Caprice, Symphonia такой поток не узнаёт.
    #[test]
    fn plays_mpeg2_aac() {
        let mut sound = tone(44_100, 1.0);
        let mut at = 0;
        while let Some(head) = header(&sound[at..]) {
            sound[at + 1] = 0xF9;
            at += head.frame_length;
        }
        middle(sound);
    }

    fn middle(sound: Vec<u8>) {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let broken = [&sound[100..4000], &[0xFF, 0xF1, 0, 0, 0, 7, 7, 1, 2, 3], &sound[4000..]].concat();
        for part in broken.chunks(500) {
            tx.try_send(Chunk::Audio(part.to_vec())).unwrap();
        }
        drop(tx);
        let (peeked, adts) = peek(ChannelMediaSource::new(rx, None, Box::new(|_| {})));
        assert!(adts);
        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel(200);
        play(peeked, &AtomicBool::new(false), &mut Speaker::new(pcm_tx), |codec| assert!(codec.starts_with("AAC")));
        let mut pcm = Vec::new();
        while let Ok(frame) = pcm_rx.try_recv() {
            pcm.extend(frame.chunks_exact(4).map(|s| i16::from_le_bytes([s[0], s[1]])));
        }
        let seconds = pcm.len() as f32 / 48_000.;
        assert!((0.85..1.1).contains(&seconds), "{seconds}");
        let crossings = pcm[9600..38400].windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        assert!((255..273).contains(&crossings), "440 Гц за 0,6 с — 264 периода, вышло {crossings}");
    }

    /// Сверка с записью настоящей станции: `AAC_FILE=…, PCM_OUT=… cargo test real_stream -- --ignored`.
    #[test]
    #[ignore]
    fn real_stream() {
        let data = std::fs::read(std::env::var("AAC_FILE").unwrap()).unwrap();
        println!("{:?}", look(&data[..data.len().min(PEEK)]));
        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel(4);
        let sink = std::thread::spawn(move || {
            let mut out = Vec::new();
            while let Some(frame) = pcm_rx.blocking_recv() { out.extend(frame); }
            out
        });
        let from = std::time::Instant::now();
        play(&data[..], &AtomicBool::new(false), &mut Speaker::new(pcm_tx), |codec| println!("{codec}"));
        let took = from.elapsed().as_secs_f64();
        let out = sink.join().unwrap();
        println!("{:.1} с звука за {took:.2} с", out.len() as f64 / 192_000.);
        std::fs::write(std::env::var("PCM_OUT").unwrap(), out).unwrap();
    }
}
