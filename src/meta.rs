//! Сведения о треке и станции из самого потока: метки ICY, теги ID3 внутри HLS,
//! плейлисты HLS, комментарии Ogg/FLAC и заголовки ответа сервера.
use url::Url;

/// Что звучит сейчас. Пустые поля — поток об этом ничего не сказал.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: String,
    /// Прямая ссылка на обложку.
    pub cover: String,
}

impl Track {
    pub fn is_empty(&self) -> bool {
        self.title.is_empty() && self.artist.is_empty()
    }

    /// «Исполнитель — Название» одной строкой.
    pub fn line(&self) -> String {
        match (self.artist.is_empty(), self.title.is_empty()) {
            (false, false) => format!("{} — {}", self.artist, self.title),
            (true, false) => self.title.clone(),
            _ => self.artist.clone(),
        }
    }

    /// Строка вида «Исполнитель - Название», как её присылает большинство станций.
    pub fn from_line(raw: &str) -> Self {
        let line = tidy(raw);
        let split = [" - ", " – ", " — "]
            .iter()
            .filter_map(|sep| line.find(sep).map(|at| (at, sep.len())))
            .min();
        match split {
            Some((at, len)) => Self {
                artist: tidy(&line[..at]),
                title: tidy(&line[at + len..]),
                ..Self::default()
            },
            None => Self { title: line, ..Self::default() },
        }
    }
}

/// Сведения о самой станции: из заголовков ответа и декодера.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub name: String,
    pub genre: String,
    pub description: String,
    /// кбит/с, 0 — неизвестно.
    pub bitrate: u32,
    pub codec: String,
}

impl Info {
    /// Заголовки `icy-*` и `ice-audio-info`. `get` отдаёт сырые байты: названия бывают и в cp1251.
    pub fn from_headers<'a>(get: impl Fn(&str) -> Option<&'a [u8]>) -> Self {
        let text = |key| get(key).map(|raw| tidy(&decode(raw))).filter(|s| !is_filler(s)).unwrap_or_default();
        let number = |raw: &str| raw.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<u32>().unwrap_or(0);
        let mut bitrate = number(&text("icy-br"));
        if bitrate == 0 {
            let audio = text("ice-audio-info");
            bitrate = audio.split(';').filter_map(|p| p.trim().split_once('=')).find(|(k, _)| k.ends_with("bitrate"))
                .map_or(0, |(_, v)| number(v));
        }
        // Кое-кто пишет биты в секунду.
        if bitrate >= 8000 {
            bitrate /= 1000;
        }
        Self {
            name: text("icy-name"),
            genre: Some(text("icy-genre")).filter(|g| !["misc", "various", "genre"].contains(&g.to_lowercase().as_str())).unwrap_or_default(),
            description: text("icy-description"),
            bitrate,
            codec: String::new(),
        }
    }

    /// «MP3, 128 кбит/с».
    pub fn quality(&self) -> String {
        let rate = if self.bitrate > 0 { format!("{} кбит/с", self.bitrate) } else { String::new() };
        [self.codec.as_str(), rate.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Сменился трек. Пустой — поток сообщил, что названия сейчас нет (новости, реклама).
    Track(Track),
    Info(Info),
    Codec(String),
}

/// Заглушки, которые серверы ставят вместо настоящего текста.
fn is_filler(s: &str) -> bool {
    let low = s.to_lowercase();
    low.is_empty() || low.starts_with("unspecified") || ["-", "unknown", "no name", "my station name", "various", "none", "n/a", "(null)"].contains(&low.as_str())
}

/// Убрать лишние пробелы, сущности HTML и управляющие символы.
fn tidy(raw: &str) -> String {
    let text = decode_entities(raw);
    // Метку порядка байтов некоторые станции ставят перед каждым названием.
    let text: String = text.chars().filter(|c| !matches!(c, '\u{feff}' | '\u{200b}')).map(|c| if c.is_control() { ' ' } else { c }).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim();
    if text == "-" || text == "–" || text == "—" { String::new() } else { text.to_string() }
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.char_indices().take(10).find(|(_, c)| *c == ';').map(|(i, _)| i);
        let decoded = end.and_then(|end| match &rest[1..end] {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            code => {
                let digits = code.strip_prefix('#')?;
                let n = match digits.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => digits.parse().ok()?,
                };
                char::from_u32(n)
            }
        });
        match (decoded, end) {
            (Some(c), Some(end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Текст в неизвестной кодировке. Большинство станций шлёт UTF-8, старые русские — Windows-1251,
/// западные — Latin-1. Кириллица идёт подряд, а «é» в «Beyoncé» стоит одна: по этому их и различаем.
pub fn decode(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(text) => repair(text),
        Err(_) if has_run(raw) => raw.iter().map(|&b| cp1251(b)).collect(),
        Err(_) => raw.iter().map(|&b| char::from(b)).collect(),
    }
}

fn has_run(raw: &[u8]) -> bool {
    raw.windows(3).any(|w| w.iter().all(|&b| b >= 0xC0 || b == 0xA8 || b == 0xB8))
}

/// Сервер мог принять Windows-1251 или UTF-8 за Latin-1 и перекодировать: «Ìåëüíèöà», «ÐœÐµÐ»ÑŒÐ½Ð¸Ñ†Ð°».
fn repair(text: &str) -> String {
    if text.is_ascii() {
        return text.to_string();
    }
    let Some(bytes) = text.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect::<Option<Vec<u8>>>() else {
        return text.to_string();
    };
    match std::str::from_utf8(&bytes) {
        Ok(inner) => inner.to_string(),
        Err(_) if has_run(&bytes) => bytes.iter().map(|&b| cp1251(b)).collect(),
        Err(_) => text.to_string(),
    }
}

fn cp1251(b: u8) -> char {
    match b {
        0xC0..=0xFF => char::from_u32(0x0410 + u32::from(b) - 0xC0).unwrap_or('?'),
        0xA8 => 'Ё',
        0xB8 => 'ё',
        0xB2 => 'І',
        0xB3 => 'і',
        0xAA => 'Є',
        0xBA => 'є',
        0xAF => 'Ї',
        0xBF => 'ї',
        0xA5 => 'Ґ',
        0xB4 => 'ґ',
        0xB9 => '№',
        0x85 => '…',
        0x91 => '‘',
        0x92 => '’',
        0x93 | 0x84 => '“',
        0x94 => '”',
        0x96 => '–',
        0x97 => '—',
        _ => char::from(b),
    }
}

/// Ссылка на картинку, а не на сайт станции: в `StreamUrl` бывает и то и другое.
pub fn cover_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw.trim()) else { return String::new() };
    let path = url.path().to_ascii_lowercase();
    let image = [".jpg", ".jpeg", ".png", ".webp", ".gif"].iter().any(|ext| path.ends_with(ext));
    if image && matches!(url.scheme(), "http" | "https") { url.to_string() } else { String::new() }
}

/// Блок метаданных ICY. `None` — о треке в нём ничего нет, пустой трек — названия сейчас нет.
pub fn from_icy(raw: &[u8]) -> Option<Track> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let text = decode(&raw[..end]);
    let field = |key: &str| {
        let marker = format!("{key}='");
        let rest = &text[text.find(&marker)? + marker.len()..];
        let end = rest.find("';").or_else(|| rest.rfind('\''))?;
        Some(&rest[..end])
    };
    let title = field("StreamTitle")?;
    let low = title.trim_start().to_ascii_lowercase();
    let mut track = if low.starts_with("<?xml") || low.contains("<elem") {
        from_xml(title)?
    } else {
        Track::from_line(title)
    };
    // Между песнями станции пишут вместо названия адрес своего сайта.
    if track.artist.is_empty() && is_site(&track.title) {
        track = Track::default();
    }
    if !track.is_empty() {
        track.cover = field("StreamUrl").map(cover_url).unwrap_or_default();
    }
    Some(track)
}

fn is_site(text: &str) -> bool {
    let low = text.to_lowercase();
    if low.starts_with("http://") || low.starts_with("https://") || low.starts_with("www.") {
        return !low.contains(char::is_whitespace);
    }
    low == text
        && !text.contains(char::is_whitespace)
        && text.rsplit_once('.').is_some_and(|(name, zone)| !name.is_empty() && zone.chars().count() >= 2 && zone.chars().all(char::is_alphabetic))
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{}>", tag.to_ascii_lowercase());
    let start = lower.find(&open)? + open.len();
    let end = start + lower[start..].find(&format!("</{}>", tag.to_ascii_lowercase()))?;
    Some(tidy(&xml[start..end])).filter(|s| !s.is_empty())
}

/// Метаданные DIGISPOT: предпочитаем элемент, который играет сейчас.
fn from_xml(text: &str) -> Option<Track> {
    let playing = text.to_ascii_lowercase().find("status=\"playing\"").map_or(text, |at| &text[at..]);
    let tag = |name: &str| xml_tag(playing, name).or_else(|| xml_tag(text, name));
    let name = tag("NAME").or_else(|| tag("TITLE"));
    let artist = tag("ARTIST");
    let mut track = match (artist, name) {
        // «Исполнитель - Название» уже целиком в имени.
        (Some(a), Some(n)) if n.to_lowercase().contains(&a.to_lowercase()) => Track::from_line(&n),
        (Some(a), Some(n)) => Track { artist: a, title: n, ..Track::default() },
        (None, Some(n)) => Track::from_line(&n),
        (Some(a), None) => Track { artist: a, ..Track::default() },
        (None, None) => return None,
    };
    track.album = tag("ALBUM").unwrap_or_default();
    Some(track)
}

fn syncsafe(b: &[u8]) -> usize {
    b.iter().fold(0, |n, &x| (n << 7) | usize::from(x & 0x7f))
}

/// Длина тега ID3v2 целиком, если `data` с него начинается.
pub fn id3_len(data: &[u8]) -> Option<usize> {
    if data.len() < 10 || &data[..3] != b"ID3" {
        return None;
    }
    let footer = if data[5] & 0x10 != 0 { 10 } else { 0 };
    Some(10 + syncsafe(&data[6..10]) + footer)
}

/// Тег ID3v2.3/2.4. `None` — названия и исполнителя в нём нет: в сегментах HLS так передают одно время.
pub fn from_id3(data: &[u8]) -> Option<Track> {
    let total = id3_len(data)?;
    let (version, flags) = (data[3], data[5]);
    if !(3..=4).contains(&version) {
        return None;
    }
    let mut body = data.get(10..total.min(data.len()))?.to_vec();
    if flags & 0x80 != 0 && version == 3 {
        let mut prev = 0;
        body.retain(|&b| {
            let keep = !(prev == 0xFF && b == 0);
            prev = b;
            keep
        });
    }
    let size = |b: &[u8]| if version == 4 { syncsafe(b) } else { b.iter().fold(0, |n, &x| (n << 8) | usize::from(x)) };
    let mut at = 0;
    if flags & 0x40 != 0 {
        at = size(body.get(..4)?) + if version == 3 { 4 } else { 0 };
    }
    let mut track = Track::default();
    while let Some(head) = body.get(at..at + 10) {
        if !head[..4].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()) {
            break; // дальше заполнитель
        }
        let len = size(&head[4..8]);
        let Some(value) = body.get(at + 10..(at + 10).saturating_add(len)) else { break };
        // Сжатые и зашифрованные кадры в эфире не встречаются.
        let packed = head[9] & (if version == 4 { 0x0C } else { 0xC0 }) != 0;
        if !packed {
            match &head[..4] {
                b"TIT2" => track.title = id3_text(value),
                b"TPE1" => track.artist = id3_text(value),
                b"TALB" => track.album = id3_text(value),
                b"TDRC" | b"TYER" | b"TDAT" if track.year.is_empty() => track.year = year(&id3_text(value)),
                b"WXXX" | b"TXXX" if track.cover.is_empty() => {
                    track.cover = value.get(1..).unwrap_or_default().split(|&b| b == 0)
                        .map(|part| cover_url(&decode(part))).find(|url| !url.is_empty()).unwrap_or_default();
                }
                _ => {}
            }
        }
        at += 10 + len;
    }
    if track.artist.is_empty() && !track.title.is_empty() {
        let split = Track::from_line(&track.title);
        (track.artist, track.title) = (split.artist, split.title);
    }
    (!track.is_empty()).then_some(track)
}

fn id3_text(value: &[u8]) -> String {
    let Some((&encoding, text)) = value.split_first() else { return String::new() };
    let wide = |text: &[u8], big: bool| {
        let units: Vec<u16> = text.chunks_exact(2).map(|p| if big { u16::from_be_bytes([p[0], p[1]]) } else { u16::from_le_bytes([p[0], p[1]]) })
            .take_while(|&u| u != 0).collect();
        String::from_utf16_lossy(&units)
    };
    let text = match encoding {
        1 if text.starts_with(&[0xFE, 0xFF]) => wide(&text[2..], true),
        1 if text.starts_with(&[0xFF, 0xFE]) => wide(&text[2..], false),
        1 => wide(text, false),
        2 => wide(text, true),
        0 | 3 => decode(text.split(|&b| b == 0).next().unwrap_or_default()),
        // Байта кодировки нет: текст начинается сразу.
        _ => decode(value.split(|&b| b == 0).next().unwrap_or_default()),
    };
    tidy(&text)
}

/// Год из «1979-01-01» или «1979».
pub fn year(raw: &str) -> String {
    let digits: String = raw.trim().chars().take_while(char::is_ascii_digit).collect();
    if digits.len() == 4 && (digits.starts_with("19") || digits.starts_with("20")) { digits } else { String::new() }
}

/// Атрибут строки плейлиста: `X-TITLE="…"`.
pub fn attr<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let found = line.match_indices(&needle).map(|(at, _)| at)
        .find(|&at| at == 0 || matches!(line.as_bytes()[at - 1], b',' | b':' | b' '))?;
    let rest = &line[found + needle.len()..];
    Some(&rest[..rest.find('"')?])
}

/// `#EXT-X-DATERANGE` с названием песни.
pub fn from_daterange(line: &str) -> Option<Track> {
    let get = |keys: &[&str]| keys.iter().find_map(|key| attr(line, key)).map(tidy).unwrap_or_default();
    let track = Track {
        title: get(&["X-TITLE", "X-SONG", "X-COM-TITLE"]),
        artist: get(&["X-ARTIST", "X-COM-ARTIST"]),
        album: get(&["X-ALBUM", "X-COM-ALBUM"]),
        year: String::new(),
        cover: ["X-COVER", "X-IMAGE", "X-ARTWORK", "X-ARTWORK-URL", "X-COM-ARTWORK"].iter().filter_map(|key| attr(line, key))
            .map(cover_url).find(|url| !url.is_empty()).unwrap_or_default(),
    };
    (!track.is_empty()).then_some(track)
}

/// Подпись сегмента: `#EXTINF:10,Исполнитель - Название` или `title="…",artist="…"`.
/// Одиночное слово («live», «no desc») за название не считаем.
pub fn from_extinf(line: &str) -> Option<Track> {
    let (_, label) = line.strip_prefix("#EXTINF:")?.split_once(',')?;
    if let Some(title) = attr(label, "title") {
        let track = Track { title: tidy(title), artist: attr(label, "artist").map(tidy).unwrap_or_default(), ..Track::default() };
        return (!track.is_empty()).then_some(track);
    }
    let track = Track::from_line(label);
    (!track.artist.is_empty() && !track.title.is_empty()).then_some(track)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn track(artist: &str, title: &str) -> Track {
        Track { artist: artist.into(), title: title.into(), ..Track::default() }
    }

    #[test]
    fn station_site_is_not_a_song() {
        for site in ["radiovanya.ru", "www.Example.com", "https://example.com/live"] {
            assert_eq!(from_icy(format!("StreamTitle='{site}';").as_bytes()), Some(Track::default()), "{site}");
        }
        for song in ["S.O.S.", "R.E.M", "Mr. Vain", "Кино - radio.ru"] {
            assert!(!from_icy(format!("StreamTitle='{song}';").as_bytes()).unwrap().is_empty(), "{song}");
        }
    }

    #[test]
    fn icy_gives_artist_title_and_cover() {
        let got = from_icy(b"StreamTitle='Santana - Migra';StreamUrl='http://img.example.com/covers/l/9585.jpg';\0\0").unwrap();
        assert_eq!(got, Track { cover: "http://img.example.com/covers/l/9585.jpg".into(), ..track("Santana", "Migra") });
        // Ссылка на сайт станции — не обложка.
        assert_eq!(from_icy(b"StreamTitle='Don't Stop - Live';StreamUrl='https://radio.example.com/';"), Some(track("Don't Stop", "Live")));
        assert_eq!(from_icy("StreamTitle='\u{feff}Korn - Kiss';".as_bytes()), Some(track("Korn", "Kiss")));
        assert_eq!(from_icy(b"StreamTitle='News at nine';"), Some(track("", "News at nine")));
        // Названия сейчас нет: прежнее пора убрать.
        for empty in [&b"StreamTitle='';\0"[..], b"StreamTitle=' - ';", b"StreamTitle='';StreamUrl='https://a.example/x.jpg';adw_ad='true';"] {
            assert_eq!(from_icy(empty), Some(Track::default()));
        }
        assert_eq!(from_icy(b"StreamUrl='https://a.example/x.jpg';"), None);
    }

    #[test]
    fn old_encodings_are_readable() {
        let cp: Vec<u8> = [&b"StreamTitle='"[..], &[0xCC, 0xE5, 0xEB, 0xFC, 0xED, 0xE8, 0xF6, 0xE0], b" - ", &[0xB8, 0xEB, 0xEA, 0xE8], b"';"].concat();
        assert_eq!(from_icy(&cp), Some(track("Мельница", "ёлки")));
        assert_eq!(from_icy("StreamTitle='Мельница - Рапунцель';".as_bytes()), Some(track("Мельница", "Рапунцель")));
        assert_eq!(decode(b"Beyonc\xE9 - Halo"), "Beyoncé - Halo");
        assert_eq!(decode("Beyoncé".as_bytes()), "Beyoncé");
        // Сервер перекодировал уже испорченное.
        assert_eq!(decode("Ìåëüíèöà".as_bytes()), "Мельница");
        let twice: String = "Мельница".bytes().map(char::from).collect();
        assert_eq!(decode(twice.as_bytes()), "Мельница");
        assert_eq!(tidy("Guns &amp; Roses  &#39;91 &#x27; R&B &"), "Guns & Roses '91 ' R&B &");
    }

    #[test]
    fn digispot_xml() {
        let sample = concat!(
            "StreamTitle='<?xml version=\"1.0\" encoding=\"utf-8\" ?>",
            "<ELEM_LIST><ELEM PLAYER_ID=\"OBJID_PLAY_X1\" PLAYER_NAME=\"Плеер\" SCH_ID=\"9\" SCH_NAME=\"Пример Радио\" STATUS=\"preloaded\">",
            "<BLK_TYPE>Б</BLK_TYPE><TYPE>М</TYPE>",
            "<NAME>Пример Артист - Название трека</NAME><ARTIST>ПРИМЕР АРТИСТ</ARTIST>",
            "<AUTHOR>Артист П.</AUTHOR><ALBUM>Альбом</ALBUM><DBID>4481</DBID>';\0"
        );
        assert_eq!(from_icy(sample.as_bytes()), Some(Track { album: "Альбом".into(), ..track("Пример Артист", "Название трека") }));
        let separate = "StreamTitle='<?xml version=\"1.0\"?><ELEM_LIST><ELEM><NAME>Blue &amp; Green</NAME><ARTIST>Miles Davis</ARTIST></ELEM></ELEM_LIST>';";
        assert_eq!(from_icy(separate.as_bytes()), Some(track("Miles Davis", "Blue & Green")));
        assert_eq!(from_icy(b"StreamTitle='<?xml version=\"1.0\"?><ELEM_LIST><ELEM STATUS=\"preloaded';"), None, "обрывок");
    }

    /// Тег собран как у вещания через HLS: версия 2.3, кадры с чужими флагами.
    pub(crate) fn id3(version: u8, frames: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, value) in frames {
            body.extend_from_slice(*id);
            let n = value.len() as u32;
            body.extend_from_slice(&if version == 4 { [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f] } else { n.to_be_bytes() });
            body.extend_from_slice(&[if version == 3 { 0xC0 } else { 0 }, 0]);
            body.extend_from_slice(value);
        }
        let n = body.len();
        let mut tag = b"ID3".to_vec();
        tag.extend_from_slice(&[version, 0, 0, (n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]);
        tag.extend_from_slice(&body);
        tag
    }

    #[test]
    fn id3_tags_of_hls_segments() {
        let tag = id3(3, &[(b"TRCK", b"\x0310"), (b"TIT2", b"\x03Number One"), (b"TDAT", b"\x031979-01-01"), (b"TPE1", b"\x03Some Band"), (b"TALB", b"\x03First Album")]);
        assert_eq!(id3_len(&tag), Some(tag.len()));
        assert_eq!(from_id3(&tag), Some(Track { album: "First Album".into(), year: "1979".into(), ..track("Some Band", "Number One") }));
        let wide: Vec<u8> = [1, 0xFF, 0xFE].into_iter().chain("Песня".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        let tag = id3(4, &[(b"TIT2", &wide), (b"TPE1", b"\x00\xC3\xF0\xF3\xEF\xEF\xE0"), (b"WXXX", b"\x00artworkURL\x00https://a.example/c.png")]);
        assert_eq!(from_id3(&tag), Some(Track { cover: "https://a.example/c.png".into(), ..track("Группа", "Песня") }));
        // Одно имя на двоих.
        assert_eq!(from_id3(&id3(4, &[(b"TIT2", b"\x03Band - Song")])), Some(track("Band", "Song")));
        // Метка времени Apple и обрывки.
        assert_eq!(from_id3(&id3(4, &[(b"PRIV", b"com.apple.streaming.transportStreamTimestamp\0\0\0\0\0\0\0\0\0")])), None);
        for cut in 0..tag.len() {
            let _ = from_id3(&tag[..cut]);
        }
    }

    #[test]
    fn playlist_lines() {
        let line = "#EXT-X-DATERANGE:ID=\"1\",CLASS=\"song\",X-ARTIST=\"Кино\",X-TITLE=\"Кукушка\",X-ALBUM=\"Чёрный альбом\",X-COVER=\"https://a.example/k.webp\"";
        assert_eq!(from_daterange(line), Some(Track { album: "Чёрный альбом".into(), cover: "https://a.example/k.webp".into(), ..track("Кино", "Кукушка") }));
        assert_eq!(from_daterange("#EXT-X-DATERANGE:ID=\"2\",START-DATE=\"2027-01-01T00:00:00Z\""), None);
        assert_eq!(from_extinf("#EXTINF:9.98,Queen - Innuendo"), Some(track("Queen", "Innuendo")));
        assert_eq!(from_extinf("#EXTINF:10,title=\"Innuendo\",artist=\"Queen\""), Some(track("Queen", "Innuendo")));
        for plain in ["#EXTINF:6.000,", "#EXTINF:6,live", "#EXTINF:10,no desc", "#EXTINF:10"] {
            assert_eq!(from_extinf(plain), None, "{plain}");
        }
    }

    #[test]
    fn station_headers() {
        let info = |pairs: &'static [(&'static str, &'static [u8])]| Info::from_headers(move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v));
        assert_eq!(info(&[("icy-genre", b"Misc")]).genre, "");
        let got = info(&[("icy-name", b"Groove Salad [SomaFM]"), ("icy-genre", b"Ambient Chill"), ("icy-br", b"128, 128"), ("icy-description", b"Unspecified description")]);
        assert_eq!((got.name.as_str(), got.genre.as_str(), got.description.as_str(), got.bitrate), ("Groove Salad [SomaFM]", "Ambient Chill", "", 128));
        assert_eq!(info(&[("ice-audio-info", b"channels=2;samplerate=48000;bitrate=192")]).bitrate, 192);
        assert_eq!(info(&[("icy-br", b"320000")]).bitrate, 320);
        assert_eq!(Info { codec: "MP3".into(), bitrate: 128, ..Info::default() }.quality(), "MP3, 128 кбит/с");
        assert_eq!(Info::default().quality(), "");
    }
}
