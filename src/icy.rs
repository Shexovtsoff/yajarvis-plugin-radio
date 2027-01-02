//! Streaming Icecast/Shoutcast demuxer: strips interleaved ICY metadata frames
//! from audio bytes and forwards what they say about the track over a callback.
//! Tags found outside the audio (HLS) travel in the same queue, so a title shows up
//! together with its song and not when the segment was downloaded.
use crate::meta::{self, Track};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Mutex;
use symphonia::core::io::MediaSource;
use tokio::sync::mpsc::Receiver;

pub enum Chunk {
    Audio(Vec<u8>),
    Track(Track),
}

pub struct ChannelMediaSource {
    rx: Mutex<Receiver<Chunk>>,
    buf: Vec<u8>,
    pos: usize,
    metaint: Option<usize>,
    audio_left: usize,
    on_track: Box<dyn Fn(Track) + Send + Sync>,
    /// The ICY channel has already named a track: only then an empty title means «no title now».
    named: bool,
    eof: bool,
}

impl ChannelMediaSource {
    pub fn new(
        rx: Receiver<Chunk>,
        metaint: Option<usize>,
        on_track: Box<dyn Fn(Track) + Send + Sync>,
    ) -> Self {
        let initial = metaint.unwrap_or(0);
        Self {
            rx: Mutex::new(rx),
            buf: Vec::new(),
            pos: 0,
            metaint: metaint.filter(|&m| m > 0),
            audio_left: initial,
            on_track,
            named: false,
            eof: false,
        }
    }

    fn refill(&mut self) -> bool {
        if self.pos < self.buf.len() {
            return true;
        }
        if self.eof {
            return false;
        }
        loop {
            let next = self.rx.lock().unwrap().blocking_recv();
            match next {
                Some(Chunk::Audio(chunk)) if !chunk.is_empty() => {
                    self.buf = chunk;
                    self.pos = 0;
                    return true;
                }
                Some(Chunk::Track(track)) => (self.on_track)(track),
                _ => {
                    self.eof = true;
                    return false;
                }
            }
        }
    }

    fn read_exact_raw(&mut self, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            if !self.refill() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended"));
            }
            let avail = self.buf.len() - self.pos;
            let take = avail.min(out.len());
            out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            let rest = &mut out[take..];
            // Rebind slice lifetime cleanly
            let len = rest.len();
            let ptr = rest.as_mut_ptr();
            // SAFETY: disjoint tail of `out`
            out = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
        }
        Ok(())
    }

    fn consume_metadata(&mut self) -> io::Result<()> {
        let mut len_byte = [0u8; 1];
        self.read_exact_raw(&mut len_byte)?;
        let meta_len = usize::from(len_byte[0]) * 16;
        if meta_len == 0 {
            return Ok(());
        }
        let mut meta = vec![0u8; meta_len];
        self.read_exact_raw(&mut meta)?;
        if let Some(track) = meta::from_icy(&meta)
            && (self.named || !track.is_empty())
        {
            self.named = true;
            (self.on_track)(track);
        }
        Ok(())
    }
}

impl Read for ChannelMediaSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let Some(metaint) = self.metaint else {
            if !self.refill() {
                return Ok(0);
            }
            let avail = self.buf.len() - self.pos;
            let take = avail.min(out.len());
            out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            return Ok(take);
        };

        if self.audio_left == 0 {
            if self.consume_metadata().is_err() {
                return Ok(0);
            }
            self.audio_left = metaint;
        }
        if !self.refill() {
            return Ok(0);
        }
        let avail = self.buf.len() - self.pos;
        let take = avail.min(out.len()).min(self.audio_left);
        out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
        self.pos += take;
        self.audio_left -= take;
        Ok(take)
    }
}

impl Seek for ChannelMediaSource {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "live radio stream is not seekable"))
    }
}

impl MediaSource for ChannelMediaSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn strips_interleaved_icy_metadata_from_audio() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let titles = Arc::new(Mutex::new(Vec::new()));
        let t_log = titles.clone();
        let meta = b"StreamTitle='Artist - Track';\0\0\0";
        let empty = b"StreamTitle='';\0";
        assert_eq!(meta.len(), 32);
        let mut wire = Vec::new();
        // Before the first title an empty one says nothing.
        wire.extend_from_slice(b"0123");
        wire.push(1);
        wire.extend_from_slice(empty);
        wire.extend_from_slice(b"ABCD");
        wire.push(2); // 2 * 16 = 32 bytes
        wire.extend_from_slice(meta);
        wire.extend_from_slice(b"EFGH");
        wire.push(1);
        wire.extend_from_slice(empty);
        tx.blocking_send(Chunk::Track(Track { title: "From playlist".into(), ..Track::default() })).unwrap();
        tx.blocking_send(Chunk::Audio(wire)).unwrap();
        drop(tx);

        let mut src = ChannelMediaSource::new(
            rx,
            Some(4),
            Box::new(move |t| t_log.lock().unwrap().push(t.line())),
        );
        let mut out = Vec::new();
        src.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"0123ABCDEFGH");
        assert_eq!(*titles.lock().unwrap(), ["From playlist", "Artist — Track", ""]);
    }
}
