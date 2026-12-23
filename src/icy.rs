//! Streaming Icecast/Shoutcast demuxer: strips interleaved ICY metadata frames
//! from audio bytes and forwards `StreamTitle` updates over a callback.
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Mutex;
use symphonia::core::io::MediaSource;
use tokio::sync::mpsc::Receiver;

pub struct ChannelMediaSource {
    rx: Mutex<Receiver<Vec<u8>>>,
    buf: Vec<u8>,
    pos: usize,
    metaint: Option<usize>,
    audio_left: usize,
    on_title: Box<dyn Fn(String) + Send + Sync>,
    eof: bool,
}

impl ChannelMediaSource {
    pub fn new(
        rx: Receiver<Vec<u8>>,
        metaint: Option<usize>,
        on_title: Box<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        let initial = metaint.unwrap_or(0);
        Self {
            rx: Mutex::new(rx),
            buf: Vec::new(),
            pos: 0,
            metaint: metaint.filter(|&m| m > 0),
            audio_left: initial,
            on_title,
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
        match self.rx.lock().unwrap().blocking_recv() {
            Some(chunk) if !chunk.is_empty() => {
                self.buf = chunk;
                self.pos = 0;
                true
            }
            _ => {
                self.eof = true;
                false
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
        if let Some(title) = parse_stream_title(&meta) {
            (self.on_title)(title);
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

fn decode_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let lower = xml.to_ascii_lowercase();
    let start = lower.find(&open.to_ascii_lowercase())? + open.len();
    let rest_lower = &lower[start..];
    let end = rest_lower.find(&close.to_ascii_lowercase())?;
    let val = decode_xml_entities(xml[start..start + end].trim());
    let cleaned = val.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_string())
}

fn parse_xml_elem_title(text: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    // Prefer an element marked STATUS="playing" if present, otherwise scan from start.
    let slice = if let Some(pos) = low.find("status=\"playing\"") {
        &text[pos..]
    } else {
        text
    };
    let name = xml_tag(slice, "NAME")
        .or_else(|| xml_tag(text, "NAME"))
        .or_else(|| xml_tag(slice, "TITLE"))
        .or_else(|| xml_tag(text, "TITLE"));
    let artist = xml_tag(slice, "ARTIST").or_else(|| xml_tag(text, "ARTIST"));
    match (artist, name) {
        (Some(a), Some(n)) => {
            if n.to_lowercase().contains(&a.to_lowercase()) {
                Some(n)
            } else {
                Some(format!("{a} — {n}"))
            }
        }
        (None, Some(n)) => Some(n),
        (Some(a), None) => Some(a),
        (None, None) => None,
    }
}

pub fn clean_stream_title(raw_title: &str) -> Option<String> {
    let trimmed = raw_title.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("<?xml") || low.contains("<elem_list") || low.contains("<elem ") {
        return parse_xml_elem_title(trimmed);
    }
    Some(trimmed.to_string())
}

pub fn parse_stream_title(raw: &[u8]) -> Option<String> {
    let trimmed = raw.iter().copied().take_while(|&b| b != 0).collect::<Vec<_>>();
    let text = String::from_utf8_lossy(&trimmed);
    let marker = "StreamTitle='";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find("';").or_else(|| rest.rfind('\''))?;
    clean_stream_title(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn parses_icy_stream_title() {
        assert_eq!(
            parse_stream_title(b"StreamTitle='Boards of Canada - Roygbiv';StreamUrl='';\0\0"),
            Some("Boards of Canada - Roygbiv".to_string())
        );
        assert_eq!(parse_stream_title(b"StreamTitle='';\0"), None);
    }

    #[test]
    fn parses_digispot_xml_stream_title() {
        let sample = concat!(
            "StreamTitle='<?xml version=\"1.0\" encoding=\"utf-8\" ?>",
            "<ELEM_LIST><ELEM PLAYER_ID=\"OBJID_PLAY_X1\" PLAYER_NAME=\"Плеер\" ",
            "SCH_ID=\"9\" SCH_NAME=\"Пример Радио\" STATUS=\"preloaded\">",
            "<BLK_TYPE>Б</BLK_TYPE><TYPE>М</TYPE>",
            "<NAME>Пример Артист - Название трека</NAME><ARTIST>ПРИМЕР АРТИСТ</ARTIST>",
            "<AUTHOR>Артист П.</AUTHOR><ALBUM>Альбом</ALBUM><DBID>4481</DBID>';\0"
        );
        assert_eq!(
            parse_stream_title(sample.as_bytes()),
            Some("Пример Артист - Название трека".to_string())
        );
        let separate = "StreamTitle='<?xml version=\"1.0\"?><ELEM_LIST><ELEM><NAME>Blue &amp; Green</NAME><ARTIST>Miles Davis</ARTIST></ELEM></ELEM_LIST>';";
        assert_eq!(
            parse_stream_title(separate.as_bytes()),
            Some("Miles Davis — Blue & Green".to_string())
        );
        assert_eq!(
            parse_stream_title(b"StreamTitle='<?xml version=\"1.0\"?><ELEM_LIST><ELEM STATUS=\"preloaded';"),
            None
        );
    }

    #[test]
    fn strips_interleaved_icy_metadata_from_audio() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let titles = Arc::new(Mutex::new(Vec::new()));
        let t_log = titles.clone();
        let meta = b"StreamTitle='Artist - Track';\0\0\0";
        assert_eq!(meta.len(), 32);
        let mut wire = Vec::new();
        wire.extend_from_slice(b"ABCD");
        wire.push(2); // 2 * 16 = 32 bytes
        wire.extend_from_slice(meta);
        wire.extend_from_slice(b"EFGH");
        tx.blocking_send(wire).unwrap();
        drop(tx);

        let mut src = ChannelMediaSource::new(
            rx,
            Some(4),
            Box::new(move |t| t_log.lock().unwrap().push(t)),
        );
        let mut out = Vec::new();
        src.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"ABCDEFGH");
        assert_eq!(*titles.lock().unwrap(), vec!["Artist - Track".to_string()]);
    }
}
