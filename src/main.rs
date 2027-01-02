//! Интернет-радио для YaJarvis.
//! Поддерживает MP3, AAC, Ogg Vorbis, FLAC и WAV, сведения о треке из самого потока
//! (ICY, ID3, плейлисты HLS, комментарии Ogg/FLAC) и динамический список станций (settings.table).
mod aac;
mod catalog;
mod hls;
mod icy;
mod meta;
mod player;
mod shout;

use catalog::{Catalog, Hub, List, Source};
use meta::{Event, Info, Track};
use jarvis_plugin_sdk::{
    Map, Plugin, Response, Value, json,
    process::{HostLink, serve_rpc},
};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinHandle;
use url::Url;

const MAX_STATIONS: usize = 100;
const LAST_STATION_FILE: &str = "last_station.txt";
const FAVORITES_FILE: &str = "favorites.json";
const QUEUE_ORDER_FILE: &str = "queue_order.json";
const RECENT_FILE: &str = "recent.json";
const MAX_RECENT: usize = 30;
/// Станции из каталогов, которые включали или добавили в избранное.
const GUESTS_FILE: &str = "catalog_stations.json";
const MAX_CATALOGS: usize = 20;
const CATALOGS_HINT: &str = "Репозиторий GitHub: «владелец/название» или ссылка на репозиторий, папку, файл .m3u. Списки появятся в библиотеке плеера.\nКак завести свой: https://github.com/Shexovtsoff/yajarvis-plugin-radio/blob/main/docs/CATALOG.md";
const CATALOGS_GUIDE: &str = "Как завести свой: https://github.com/Shexovtsoff/yajarvis-plugin-radio/blob/main/docs/CATALOG.md";
/// Сколько станций показывать в очереди большого списка.
const MAX_NEXT: usize = 50;

#[derive(Clone, Debug)]
struct Station {
    id: String,
    name: String,
    name_norm: String,
    url: String,
    icon: String,
    referer: String,
    genre: String,
    genre_norm: String,
    aliases: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Playing,
    Paused,
}

struct State {
    stations: Vec<Station>,
    /// Станции не из настроек: из каталогов GitHub.
    guests: Vec<Station>,
    /// Список каталога, из которого включили станцию: по нему идут «следующая» и «предыдущая».
    line: Vec<Station>,
    settings_keys: Vec<(String, String)>,
    default_station: String,
    current_id: Option<String>,
    favorites: BTreeSet<String>,
    track: Track,
    info: Info,
    /// Когда станцию слушали в последний раз, мс. Свежие впереди.
    recent: Vec<(String, u64)>,
    phase: Phase,
    pos: f64,
    error: String,
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    task: Option<JoinHandle<()>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            stations: Vec::new(),
            guests: Vec::new(),
            line: Vec::new(),
            settings_keys: Vec::new(),
            default_station: String::new(),
            current_id: None,
            favorites: BTreeSet::new(),
            track: Track::default(),
            info: Info::default(),
            recent: Vec::new(),
            phase: Phase::Idle,
            pos: 0.0,
            error: String::new(),
            generation: 0,
            cancel: None,
            task: None,
        }
    }
}

impl State {
    fn station(&self, id: &str) -> Option<&Station> {
        self.known().find(|s| s.id == id)
    }

    fn known(&self) -> impl Iterator<Item = &Station> {
        self.stations.iter().chain(&self.guests)
    }

    fn current(&self) -> Option<&Station> {
        self.station(self.current_id.as_deref()?)
    }

    /// Станции, среди которых переключают.
    fn queue(&self) -> &[Station] {
        if self.line.is_empty() { &self.stations } else { &self.line }
    }

    fn liked(&self) -> impl Iterator<Item = &Station> {
        self.known().filter(|s| self.favorites.contains(&s.id))
    }

    /// Запомнить станцию каталога и забыть те, что больше не нужны.
    fn admit(&mut self, station: &Station) {
        if self.station(&station.id).is_none() {
            self.guests.push(station.clone());
        }
        let keep = |id: &str| id == station.id || self.favorites.contains(id) || self.current_id.as_deref() == Some(id) || self.recent.iter().any(|(r, _)| r == id);
        let guests = self.guests.iter().filter(|s| keep(&s.id)).cloned().collect();
        self.guests = guests;
    }
}

fn station_keys(stations: &[Station]) -> Vec<(String, String)> {
    stations
        .iter()
        .map(|s| (s.name.clone(), s.url.clone()))
        .collect()
}

fn apply_saved_order(stations: Vec<Station>, saved_ids: &[String]) -> Vec<Station> {
    if saved_ids.is_empty() || stations.len() < 2 {
        return stations;
    }
    let mut remaining = stations;
    let mut ordered = Vec::with_capacity(remaining.len());
    for id in saved_ids {
        if let Some(pos) = remaining.iter().position(|s| s.id == *id) {
            ordered.push(remaining.remove(pos));
        }
    }
    ordered.extend(remaining);
    ordered
}

fn next_station_indices(stations: &[Station], current_id: Option<&str>) -> (usize, Vec<usize>) {
    if stations.is_empty() {
        return (0, Vec::new());
    }
    let start = current_id
        .and_then(|id| stations.iter().position(|s| s.id == id))
        .unwrap_or(0);
    let len = stations.len();
    let indices = (1..len).map(|offset| (start + offset) % len).collect();
    (start, indices)
}

fn reorder_next_stations(
    stations: &mut Vec<Station>,
    current_id: Option<&str>,
    index: usize,
    to: usize,
    expected: &str,
    target: &str,
) -> Result<bool, String> {
    let (start, next_indices) = next_station_indices(stations, current_id);
    if next_indices.is_empty() {
        return Err("Очередь пуста.".into());
    }
    let (Some(&from_pos), Some(&to_pos)) = (next_indices.get(index), next_indices.get(to)) else {
        return Err("Неверная позиция в очереди.".into());
    };
    if stations[from_pos].id != expected || stations[to_pos].id != target {
        return Err("Очередь уже изменилась.".into());
    }
    if index == to {
        return Ok(false);
    }
    let anchor = stations[start].clone();
    let mut next_items: Vec<Station> = next_indices.iter().map(|&i| stations[i].clone()).collect();
    let moved = next_items.remove(index);
    next_items.insert(to, moved);
    let mut rebuilt = Vec::with_capacity(stations.len());
    rebuilt.push(anchor);
    rebuilt.extend(next_items);
    *stations = rebuilt;
    Ok(true)
}

fn resolve_next_station(
    stations: &[Station],
    current_id: Option<&str>,
    index: usize,
    expected: Option<&str>,
) -> Result<Station, String> {
    let (_, next_indices) = next_station_indices(stations, current_id);
    let Some(&pos) = next_indices.get(index) else {
        return Err("Неверная позиция в очереди.".into());
    };
    let station = &stations[pos];
    if let Some(exp) = expected
        && !exp.is_empty()
        && station.id != exp
    {
        return Err("Очередь уже изменилась.".into());
    }
    Ok(station.clone())
}

fn norm(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        for lc in ch.to_lowercase() {
            let mapped = if lc == 'ё' { 'е' } else { lc };
            if mapped.is_alphanumeric() {
                out.push(mapped);
                prev_space = false;
            } else if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        }
    }
    out.trim().to_string()
}

fn valid_stream_url(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("пустая ссылка".into());
    }
    let url = Url::parse(trimmed).map_err(|_| "некорректный URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("ссылка должна начинаться с http:// или https://".into());
    }
    if url.host_str().is_none() {
        return Err("в ссылке нет адреса сервера".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("ссылка с логином/паролем запрещена".into());
    }
    let path = url.path().to_ascii_lowercase();
    if path.ends_with(".pls") || path.ends_with(".m3u") {
        return Err("плейлисты .m3u/.pls пока не поддерживаются, укажите прямой URL потока или .m3u8".into());
    }
    Ok(())
}

fn valid_icon_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let url = Url::parse(trimmed).map_err(|_| "некорректный URL иконки".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("ссылка на иконку должна начинаться с http:// или https://".into());
    }
    if url.host_str().is_none() {
        return Err("в ссылке на иконку нет адреса сервера".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("ссылка на иконку с логином/паролем запрещена".into());
    }
    Ok(trimmed.to_string())
}

fn station_id(idx: usize, name: &str, url: &str) -> String {
    let mut h: u64 = 14695981039346656037;
    for b in format!("{idx}:{name}:{url}").bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(1099511628211);
    }
    format!("st-{h:010x}")
}

fn parse_aliases(val: Option<&Value>) -> Vec<String> {
    let Some(v) = val else { return Vec::new() };
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(norm)
            .filter(|s| !s.is_empty())
            .collect();
    }
    v.as_str()
        .unwrap_or("")
        .split([',', ';'])
        .map(norm)
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_stations(settings: &Map<String, Value>) -> Vec<Station> {
    let Some(arr) = settings.get("stations").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(idx, row)| parse_station(row.as_object()?, |name, url| station_id(idx, name, url)))
        .take(MAX_STATIONS)
        .collect()
}

fn parse_station(row: &Map<String, Value>, new_id: impl FnOnce(&str, &str) -> String) -> Option<Station> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let (name, url, genre) = (text("name"), text("url"), text("genre"));
    if name.is_empty() || url.is_empty() {
        return None;
    }
    let id = Some(text("id")).filter(|id| !id.is_empty()).unwrap_or_else(|| new_id(&name, &url));
    Some(Station {
        id,
        name_norm: norm(&name),
        name,
        url,
        icon: valid_icon_url(&text("icon")).unwrap_or_default(),
        referer: valid_icon_url(&text("referer")).unwrap_or_default(),
        genre_norm: norm(&genre),
        genre,
        aliases: parse_aliases(row.get("aliases")),
    })
}

fn station_row(st: &Station) -> Value {
    json!({
        "id": st.id, "name": st.name, "url": st.url, "icon": st.icon,
        "genre": st.genre, "referer": st.referer, "aliases": st.aliases
    })
}

fn parse_sources(settings: &Map<String, Value>) -> (Vec<Source>, Vec<(String, String)>) {
    let (mut sources, mut errors) = (Vec::new(), Vec::new());
    for row in settings.get("catalogs").and_then(Value::as_array).into_iter().flatten().take(MAX_CATALOGS) {
        let raw = row["url"].as_str().unwrap_or("").trim();
        match Source::parse(raw) {
            _ if raw.is_empty() => {}
            Ok(source) if !sources.contains(&source) => sources.push(source),
            Ok(_) => {}
            Err(error) => errors.push((raw.to_string(), error)),
        }
    }
    (sources, errors)
}

fn empty_track() -> Value {
    json!({
        "ID": "",
        "Title": "",
        "Author": "",
        "Album": "",
        "Duration": 0,
        "Art": "",
        "Url": ""
    })
}

/// Станция как строка списка: без сведений о песне.
fn station_to_track(st: &Station) -> Value {
    json!({
        "ID": st.id,
        "Title": st.name,
        "Author": if st.genre.is_empty() { "Интернет-радио" } else { st.genre.as_str() },
        "Album": "Интернет-радио",
        "Duration": 0,
        "Art": st.icon,
        "Url": st.url
    })
}

/// То, что звучит сейчас. ID остаётся станцией: по нему работают избранное и очередь.
fn on_air(st: &Station, track: &Track, info: &Info) -> Value {
    let mut out = station_to_track(st);
    if st.genre.is_empty() && !info.genre.is_empty() {
        out["Author"] = json!(info.genre);
    }
    if track.is_empty() {
        return out;
    }
    let known = !track.title.is_empty() && !track.artist.is_empty();
    out["Title"] = json!(if track.title.is_empty() { &track.artist } else { &track.title });
    out["Author"] = json!(if known { &track.artist } else { &st.name });
    out["Album"] = json!(if track.album.is_empty() { &st.name } else { &track.album });
    if !track.cover.is_empty() {
        out["Art"] = json!(track.cover);
    }
    out
}

/// «Играет «Кукушка», исполнитель Кино, альбом «Чёрный альбом», станция «Волна»».
fn playing_status(st: &Station, track: &Track) -> String {
    if track.is_empty() {
        return format!("Играет «{}»", st.name);
    }
    if track.title.is_empty() || track.artist.is_empty() {
        return format!("Играет «{}», станция «{}»", track.line(), st.name);
    }
    let album = if track.album.is_empty() || track.album == track.title || track.album == track.artist {
        String::new()
    } else {
        format!(", альбом «{}»", track.album)
    };
    format!("Играет «{}», исполнитель {}{album}, станция «{}»", track.title, track.artist, st.name)
}

/// Поток назвал саму станцию, а не песню.
fn names_station(track: &Track, st: &Station, info: &Info) -> bool {
    let said = norm(&track.line());
    said == st.name_norm || (!info.name.is_empty() && said == norm(&info.name))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

fn is_generic_radio_query(raw: &str) -> bool {
    let q = norm(raw);
    q.is_empty()
        || matches!(
            q.as_str(),
            "радио"
                | "интернет радио"
                | "радиостанция"
                | "радиостанцию"
                | "станция"
                | "станцию"
                | "по умолчанию"
                | "default"
                | "любое радио"
                | "обычное радио"
        )
}

fn find_station(stations: &[Station], query: &str) -> Option<(Station, usize, i32, bool)> {
    let q = norm(query);
    if q.is_empty() || stations.is_empty() {
        return None;
    }
    for (idx, st) in stations.iter().enumerate() {
        if st.name_norm == q {
            return Some((st.clone(), idx, 100, true));
        }
        if st.aliases.iter().any(|a| a == &q) {
            return Some((st.clone(), idx, 95, true));
        }
    }
    let skip_words = ["радио", "станция", "станцию", "канал", "включи", "поставь"];
    let tokens: Vec<&str> = q
        .split_whitespace()
        .filter(|w| !skip_words.contains(w))
        .collect();
    let mut best: Option<(Station, usize, i32)> = None;
    for (idx, st) in stations.iter().enumerate() {
        let mut score = 0;
        if !st.name_norm.is_empty()
            && (st.name_norm.contains(&q) || q.contains(&st.name_norm))
        {
            score = score.max(70);
        }
        if st
            .aliases
            .iter()
            .any(|a| !a.is_empty() && (a.contains(&q) || q.contains(a.as_str())))
        {
            score = score.max(65);
        }
        if !st.genre_norm.is_empty() && st.genre_norm.contains(&q) {
            score = score.max(40);
        }
        let hay = format!("{} {} {}", st.name_norm, st.aliases.join(" "), st.genre_norm);
        let hits = tokens.iter().filter(|t| hay.contains(**t)).count() as i32;
        if hits > 0 {
            score = score.max(20 + hits * 15);
        }
        if score > best.as_ref().map_or(0, |b| b.2) {
            best = Some((st.clone(), idx, score));
        }
    }
    best.map(|(st, idx, sc)| (st, idx, sc, false))
}

/// Длинную подсказку панель обрезает где придётся.
fn cut(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_string();
    }
    text.chars().take(most - 1).chain(['…']).collect()
}

fn plural(n: usize, forms: [&'static str; 3]) -> &'static str {
    match (n % 10, n % 100) {
        (1, r) if r != 11 => forms[0],
        (2..=4, r) if !(12..=14).contains(&r) => forms[1],
        _ => forms[2],
    }
}

fn pick_default_station(
    stations: &[Station],
    current_id: Option<&str>,
    default_station: &str,
) -> Option<Station> {
    if stations.is_empty() {
        return None;
    }
    if !default_station.is_empty()
        && let Some((found, _, _, _)) = find_station(stations, default_station)
    {
        return Some(found);
    }
    if let Some(id) = current_id
        && let Some(found) = stations.iter().find(|s| s.id == id)
    {
        return Some(found.clone());
    }
    stations.first().cloned()
}

fn pick_resume_station(
    stations: &[Station],
    current_id: Option<&str>,
    default_station: &str,
) -> Option<Station> {
    if let Some(id) = current_id
        && let Some(found) = stations.iter().find(|s| s.id == id)
    {
        return Some(found.clone());
    }
    pick_default_station(stations, current_id, default_station)
}

fn parse_radio_volume(settings: &Map<String, Value>) -> f32 {
    settings
        .get("volume")
        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
        .filter(|n| n.is_finite())
        .map(|n| (n.clamp(0.0, 100.0) / 100.0) as f32)
        .unwrap_or(1.0)
}

/// Подключённые каталоги и то, что из них уже загружено.
#[derive(Default)]
struct Shelf {
    sources: Vec<Source>,
    wrong: Vec<(String, String)>,
    community: bool,
    catalogs: Vec<Catalog>,
    errors: Vec<(String, String)>,
    /// Станции открытых списков по `List::id`.
    lists: HashMap<String, Vec<Station>>,
    /// До какого времени список каталогов считаем свежим.
    until: Option<Instant>,
}

impl Shelf {
    fn list(&self, id: &str) -> Option<&List> {
        self.catalogs.iter().flat_map(|c| &c.lists).find(|l| l.id == id)
    }

    /// Список, в котором есть эта станция.
    fn holding(&self, id: &str) -> Option<&Vec<Station>> {
        self.lists.values().find(|stations| stations.iter().any(|s| s.id == id))
    }

    fn station(&self, id: &str) -> Option<&Station> {
        self.holding(id)?.iter().find(|s| s.id == id)
    }

    /// Станция или целый список по сказанному названию: сама станция и список, где она стоит.
    fn named(&self, query: &str, exact: bool) -> Option<(Station, Vec<Station>)> {
        let query = &norm(query);
        let bare = query.strip_prefix("радио ").unwrap_or(query);
        let least = if exact { 2 } else { 1 };
        let best = self.lists.values()
            .flat_map(|list| list.iter().map(move |s| (catalog::fit(s, query), s, list)))
            .filter(|(score, ..)| *score >= least)
            .max_by_key(|(score, s, _)| (*score, std::cmp::Reverse(s.name.len())));
        if let Some((_, station, list)) = best {
            return Some((station.clone(), list.clone()));
        }
        let list = self.catalogs.iter().flat_map(|c| &c.lists).find(|l| catalog::list_fits(l, query) || catalog::list_fits(l, bare))?;
        let stations = self.lists.get(&list.id)?;
        Some((stations.first()?.clone(), stations.clone()))
    }
}

struct Catalogs {
    hub: Hub,
    shelf: Mutex<Shelf>,
    /// С GitHub загружаем по одному, чтобы не спрашивать одно и то же дважды.
    gate: tokio::sync::Mutex<()>,
}

impl Catalogs {
    /// Загрузить подключённые каталоги заранее: тогда станцию оттуда можно сразу назвать голосом.
    fn warm(self: &Arc<Self>) {
        if self.shelf.lock().unwrap().sources.is_empty() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let catalogs = self.clone();
            runtime.spawn(async move { catalogs.load_for_search().await });
        }
    }

    /// Узнать, какие списки есть в каталогах. Ответы GitHub хранятся сутки, сами каталоги сверяем раз в час.
    async fn load_catalogs(&self, refresh: bool) {
        let _gate = self.gate.lock().await;
        let (sources, community) = {
            let shelf = self.shelf.lock().unwrap();
            if !refresh && shelf.until.is_some_and(|until| Instant::now() < until) {
                return;
            }
            (shelf.sources.clone(), shelf.community)
        };
        let opened = futures_util::future::join_all(sources.iter().map(|s| self.hub.open(s, refresh))).await;
        let (mut catalogs, mut errors) = (Vec::new(), Vec::new());
        for (source, result) in sources.iter().zip(opened) {
            match result {
                Ok(catalog) => catalogs.push(catalog),
                Err(error) => {
                    eprintln!("radio: каталог {}: {error}", source.label());
                    errors.push((source.label(), error));
                }
            }
        }
        if community {
            catalogs.extend(self.hub.community(&sources, refresh).await);
        }
        let mut shelf = self.shelf.lock().unwrap();
        if shelf.sources != sources || shelf.community != community {
            return; // пока загружали, настройки поменяли
        }
        if refresh {
            shelf.lists.clear();
        }
        // После сбоя пробуем снова скоро, но не на каждое открытие плеера.
        shelf.until = Some(Instant::now() + Duration::from_secs(if errors.is_empty() { 3600 } else { 300 }));
        (shelf.catalogs, shelf.errors) = (catalogs, errors);
    }

    async fn load_list(&self, id: &str, refresh: bool) -> Result<(), String> {
        self.load_catalogs(false).await;
        let list = {
            let shelf = self.shelf.lock().unwrap();
            if !refresh && shelf.lists.contains_key(id) {
                return Ok(());
            }
            shelf.list(id).cloned().ok_or("Этого списка в каталогах больше нет.")?
        };
        let stations = self.hub.stations(&list, refresh).await.map_err(|e| format!("«{}»: {e}", list.name))?;
        if stations.is_empty() {
            return Err(format!("В списке «{}» нет подходящих станций.", list.name));
        }
        self.shelf.lock().unwrap().lists.insert(list.id, stations);
        Ok(())
    }

    /// Станцию назвали голосом, а своих с таким названием нет: смотрим в подключённых каталогах.
    /// Большие каталоги целиком не загружаем, в них ищем только по открытым спискам.
    async fn load_for_search(&self) {
        const SMALL: usize = 12;
        self.load_catalogs(false).await;
        let missing: Vec<List> = {
            let shelf = self.shelf.lock().unwrap();
            shelf.catalogs.iter().filter(|c| !c.community && c.lists.len() <= SMALL).flat_map(|c| &c.lists)
                .filter(|l| !shelf.lists.contains_key(&l.id)).take(SMALL * 3).cloned().collect()
        };
        if missing.is_empty() {
            return;
        }
        let loaded = self.hub.many(missing).await;
        self.shelf.lock().unwrap().lists.extend(loaded.into_iter().map(|(list, stations)| (list.id, stations)));
    }
}

struct RadioPlugin {
    host: HostLink,
    catalogs: Arc<Catalogs>,
    state: Arc<Mutex<State>>,
    core_gain: Arc<AtomicU32>,
    radio_volume: Arc<AtomicU32>,
    gain: Arc<AtomicU32>,
    data_dir: PathBuf,
    generation_seq: AtomicU64,
}

impl RadioPlugin {
    fn new(settings: &Map<String, Value>, host: HostLink) -> Self {
        let data_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let raw_stations = parse_stations(settings);
        let settings_keys = station_keys(&raw_stations);
        let saved_order: Vec<String> = std::fs::read_to_string(data_dir.join(QUEUE_ORDER_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default();
        let stations = apply_saved_order(raw_stations, &saved_order);
        let guests: Vec<Station> = std::fs::read_to_string(data_dir.join(GUESTS_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<Map<String, Value>>>(&raw).ok())
            .unwrap_or_default()
            .iter()
            .filter_map(|row| parse_station(row, |_, url| format!("gh-{}", catalog::hash(url))))
            .collect();
        let saved_id = std::fs::read_to_string(data_dir.join(LAST_STATION_FILE))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|id| stations.iter().chain(&guests).any(|s| s.id == *id));
        let favorites: BTreeSet<String> = std::fs::read_to_string(data_dir.join(FAVORITES_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default();
        let recent = std::fs::read_to_string(data_dir.join(RECENT_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let default_station = settings
            .get("default_station")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let radio_vol = parse_radio_volume(settings);
        let (sources, wrong) = parse_sources(settings);
        let catalogs = Arc::new(Catalogs {
            hub: Hub::new(&data_dir),
            shelf: Mutex::new(Shelf { sources, wrong, community: settings.get("community") != Some(&Value::Bool(false)), ..Shelf::default() }),
            gate: tokio::sync::Mutex::default(),
        });
        catalogs.warm();
        Self {
            host,
            catalogs,
            state: Arc::new(Mutex::new(State {
                stations,
                guests,
                settings_keys,
                default_station,
                current_id: saved_id,
                favorites,
                recent,
                ..State::default()
            })),
            core_gain: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            radio_volume: Arc::new(AtomicU32::new(radio_vol.to_bits())),
            gain: Arc::new(AtomicU32::new(radio_vol.to_bits())),
            data_dir,
            generation_seq: AtomicU64::new(1),
        }
    }

    /// Всё, что требует сети, делаем до самой команды.
    async fn prepare(&self, params: &Value) -> Result<(), String> {
        let args = &params["args"];
        let id = args["id"].as_str().unwrap_or("");
        match params["op"].as_str().unwrap_or("") {
            "library" => self.catalogs.load_catalogs(args["refresh"] == true).await,
            "playlist_items" | "play_playlist" if id.starts_with("gh:") => self.catalogs.load_list(id, args["refresh"] == true).await?,
            "play" | "search" | "play_playlist" => {
                let query = args["query"].as_str().unwrap_or("").trim();
                let ours = args["autoplay"] == true || is_generic_radio_query(query)
                    || find_station(&self.state.lock().unwrap().stations, query).is_some_and(|(_, _, score, _)| score >= 65);
                if !ours {
                    self.catalogs.load_for_search().await;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Включить станцию из каталога: дальше «следующая» идёт по тому же списку.
    fn start_from(&self, station: Station, line: Vec<Station>) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap();
            if !st.stations.iter().any(|s| s.id == station.id) {
                st.line = line;
            }
        }
        self.start_station(station)
    }

    fn save_guests(&self) {
        let rows: Vec<Value> = self.state.lock().unwrap().guests.iter().map(station_row).collect();
        if let Ok(raw) = serde_json::to_string(&rows) {
            let _ = std::fs::write(self.data_dir.join(GUESTS_FILE), raw);
        }
    }

    /// Что показать под таблицей каталогов в настройках.
    fn catalog_report(&self) -> (String, &'static str) {
        let shelf = self.catalogs.shelf.lock().unwrap();
        let mut lines: Vec<String> = Vec::new();
        let counted = |n: usize| format!("{n} {}", plural(n, ["список", "списка", "списков"]));
        let bad: Vec<_> = shelf.wrong.iter().chain(&shelf.errors).collect();
        lines.extend(bad.iter().map(|(name, error)| format!("✗ {name}: {error}")));
        for catalog in shelf.catalogs.iter().filter(|c| !c.community) {
            let name = if catalog.name == catalog.source.label() { catalog.name.clone() } else { format!("{} ({})", catalog.name, catalog.source.label()) };
            lines.push(format!("✓ {name}: {}", counted(catalog.lists.len())));
        }
        let found: Vec<&str> = shelf.catalogs.iter().filter(|c| c.community).map(|c| c.name.as_str()).collect();
        if !found.is_empty() {
            lines.push(format!("От сообщества: {}", found.join(", ")));
        }
        (lines.join("\n"), if bad.is_empty() { "" } else { "warn" })
    }

    fn update_effective_gain(&self) {
        let core = f32::from_bits(self.core_gain.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        let radio = f32::from_bits(self.radio_volume.load(Ordering::Relaxed)).clamp(0.0, 1.0);
        self.gain.store((core * radio).clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn remote_state(&self) -> Value {
        build_remote_from_arc(&self.state)
    }

    fn build_snapshot(&self) -> Value {
        let st = self.state.lock().unwrap();
        let active = st.phase != Phase::Idle;
        let current = st.current();
        let track = if active {
            current
                .map(|c| on_air(c, &st.track, &st.info))
                .unwrap_or_else(empty_track)
        } else {
            empty_track()
        };
        let (_, next_indices) = next_station_indices(st.queue(), st.current_id.as_deref());
        let next: Vec<Value> = next_indices
            .iter()
            .take(MAX_NEXT)
            .map(|&i| station_to_track(&st.queue()[i]))
            .collect();
        let liked_ids: Vec<&str> = st.liked().map(|s| s.id.as_str()).collect();
        let liked = active
            && current.is_some_and(|c| st.favorites.contains(&c.id));
        // Пока звучит песня, станцию видно в названии источника.
        let source_name = match current {
            Some(c) if active && !st.track.is_empty() => format!("Радио · {}", c.name),
            _ => "Радио".into(),
        };
        // Ядро запоминает последнюю песню как название станции. В истории нужна сама станция.
        let history: Vec<Value> = st
            .recent
            .iter()
            .filter_map(|(id, at)| {
                let station = st.station(id)?;
                let on = active && st.current_id.as_deref() == Some(id.as_str());
                let mut item = station_to_track(station);
                item["Updated"] = json!(if on { now_ms() } else { *at });
                Some(item)
            })
            .collect();
        json!({
            "source": "radio",
            "source_name": source_name,
            "playing": st.phase == Phase::Playing,
            "paused": st.phase == Phase::Paused,
            "loading": false,
            "album": track["Album"],
            "track": track,
            "cover": "",
            "link": if active { current.map_or("", |c| c.url.as_str()) } else { "" },
            "pos": if active { st.pos } else { 0.0 },
            "dur": 0,
            "next": next,
            "queue": next_indices.len(),
            "wave": false,
            "can_reorder": st.line.is_empty() && st.stations.len() > 2,
            "repeat_mode": "off",
            "radio": true,
            "repeat": false,
            "liked": liked,
            "can_like": true,
            "liked_ids": liked_ids,
            "history": history,
            "error": st.error
        })
    }

    fn emit_state(&self) {
        let host = self.host.clone();
        let remote = self.remote_state();
        tokio::spawn(async move {
            let _ = host.call("music.state", remote, Duration::from_secs(2)).await;
        });
    }

    fn halt(&self, pause: bool) {
        self.remember();
        let (cancel, task) = {
            let mut st = self.state.lock().unwrap();
            st.generation = self.generation_seq.fetch_add(1, Ordering::Relaxed);
            if pause && st.current_id.is_some() {
                st.phase = Phase::Paused;
            } else {
                st.phase = Phase::Idle;
                st.track = Track::default();
                st.info = Info::default();
                st.pos = 0.0;
                st.error.clear();
            }
            (st.cancel.take(), st.task.take())
        };
        if let Some(c) = cancel {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(t) = task {
            t.abort();
        }
    }

    /// Отметить, что станцию слушали до этой минуты.
    fn remember(&self) {
        let recent = {
            let mut st = self.state.lock().unwrap();
            let Some(id) = st.current_id.clone().filter(|_| st.phase != Phase::Idle) else { return };
            st.recent.retain(|(known, _)| *known != id);
            st.recent.insert(0, (id, now_ms()));
            st.recent.truncate(MAX_RECENT);
            st.recent.clone()
        };
        if let Ok(raw) = serde_json::to_string(&recent) {
            let _ = std::fs::write(self.data_dir.join(RECENT_FILE), raw);
        }
    }

    fn start_station(&self, station: Station) -> Result<(), String> {
        valid_stream_url(&station.url).map_err(|e| format!("{}: {e}", station.name))?;
        self.halt(false);
        let generation = self.generation_seq.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let _ = std::fs::write(self.data_dir.join(LAST_STATION_FILE), &station.id);
        {
            let mut st = self.state.lock().unwrap();
            st.current_id = Some(station.id.clone());
            if !st.line.iter().any(|s| s.id == station.id) {
                st.line.clear();
            }
            st.admit(&station);
            st.track = Track::default();
            st.info = Info::default();
            st.phase = Phase::Playing;
            st.pos = 0.0;
            st.error.clear();
            st.generation = generation;
            st.cancel = Some(cancel.clone());
        }
        self.remember();
        self.save_guests();
        let state_arc = self.state.clone();
        let host = self.host.clone();
        let host_for_title = self.host.clone();
        let host_for_end = self.host.clone();
        let state_for_title = self.state.clone();
        let state_for_prog = self.state.clone();
        let state_for_end = self.state.clone();
        let gain = self.gain.clone();
        let url = station.url.clone();
        let referer = station.referer.clone();
        let name = station.name.clone();
        let helper = player::mini1_helper(&self.data_dir);
        // Сведения приходят и из потока декодера, где своей среды нет.
        let runtime = tokio::runtime::Handle::current();

        let task = tokio::spawn(async move {
            let result = player::play_stream(
                url,
                referer,
                host,
                helper,
                cancel.clone(),
                move || f32::from_bits(gain.load(Ordering::Relaxed)),
                move |event| {
                    let shown = {
                        let mut st = state_for_title.lock().unwrap();
                        st.generation == generation && apply_event(&mut st, event)
                    };
                    if shown {
                        let remote = build_remote_from_arc(&state_for_title);
                        let h = host_for_title.clone();
                        runtime.spawn(async move {
                            let _ = h.call("music.state", remote, Duration::from_secs(2)).await;
                        });
                    }
                },
                move |pos| {
                    if let Ok(mut st) = state_for_prog.lock()
                        && st.generation == generation
                    {
                        st.pos = pos;
                    }
                },
                || {},
            )
            .await;

            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let err_msg = result.err().unwrap_or_default();
            if !err_msg.is_empty() {
                eprintln!("radio: playback error ({name}): {err_msg}");
            }
            let should_emit = {
                let mut st = state_for_end.lock().unwrap();
                if st.generation != generation {
                    false
                } else {
                    st.phase = Phase::Idle;
                    st.error = err_msg;
                    st.cancel = None;
                    st.task = None;
                    true
                }
            };
            if should_emit {
                let remote = build_remote_from_arc(&state_for_end);
                let _ = host_for_end
                    .call("music.state", remote, Duration::from_secs(2))
                    .await;
            }
        });
        state_arc.lock().unwrap().task = Some(task);
        Ok(())
    }

    fn pick_default(&self) -> Option<Station> {
        let st = self.state.lock().unwrap();
        pick_default_station(&st.stations, st.current_id.as_deref(), &st.default_station)
    }

    fn pick_current_or_default(&self) -> Option<Station> {
        let st = self.state.lock().unwrap();
        st.current().cloned().or_else(|| pick_resume_station(&st.stations, st.current_id.as_deref(), &st.default_station))
    }

    fn step(&self, delta: isize) -> Result<Station, String> {
        let target = {
            let st = self.state.lock().unwrap();
            let queue = st.queue();
            if queue.is_empty() {
                return Err("Список радиостанций пуст.".into());
            }
            let len = queue.len() as isize;
            let cur = st
                .current_id
                .as_deref()
                .and_then(|id| queue.iter().position(|s| s.id == id))
                .map_or(0isize, |i| i as isize);
            let next = (cur + delta).rem_euclid(len) as usize;
            queue[next].clone()
        };
        self.start_station(target.clone())?;
        Ok(target)
    }

    fn format_list_for_llm(&self) -> String {
        let st = self.state.lock().unwrap();
        let catalogs = {
            let shelf = self.catalogs.shelf.lock().unwrap();
            let names: Vec<&str> = shelf.catalogs.iter().filter(|c| !c.community).flat_map(|c| &c.lists).take(40).map(|l| l.name.as_str()).collect();
            if names.is_empty() { String::new() } else {
                format!("\nЕщё есть списки из каталогов: {}. Станцию или список оттуда включай так же, точным названием в query.", names.join(", "))
            }
        };
        if st.stations.is_empty() && !catalogs.is_empty() {
            return format!("Своих станций нет.{catalogs}");
        }
        if st.stations.is_empty() {
            return "Список радиостанций пуст. Попросите пользователя добавить станции в настройках плагина «Радио».".into();
        }
        let mut lines = Vec::new();
        for (i, s) in st.stations.iter().enumerate() {
            let mut extra = Vec::new();
            if !s.aliases.is_empty() {
                extra.push(format!("синонимы: {}", s.aliases.join(", ")));
            }
            if !s.genre.is_empty() {
                extra.push(format!("описание: {}", s.genre));
            }
            if extra.is_empty() {
                lines.push(format!("{}. {}", i + 1, s.name));
            } else {
                lines.push(format!("{}. {} ({})", i + 1, s.name, extra.join("; ")));
            }
        }
        let default_note = pick_default_station(
            &st.stations,
            st.current_id.as_deref(),
            &st.default_station,
        )
        .map(|s| format!("\nСтанция по умолчанию: «{}».", s.name))
        .unwrap_or_default();
        format!(
            "{}{}\n\nЕсли человек не просил перечислить список, а просто хочет включить радио — не зачитывай список, сразу вызови play_music с source=\"radio\" и query=\"радио\". Для конкретной станции передай её точное название в query. Для паузы, стопа и переключения используй music_control.",
            lines.join("\n"),
            default_note + &catalogs
        )
    }

    fn save_favorites(&self, favs: &BTreeSet<String>) {
        if let Ok(raw) = serde_json::to_string_pretty(&favs.iter().collect::<Vec<_>>()) {
            let _ = std::fs::write(self.data_dir.join(FAVORITES_FILE), raw);
        }
    }

    fn save_queue_order(&self, ids: &[String]) {
        if let Ok(raw) = serde_json::to_string_pretty(ids) {
            let _ = std::fs::write(self.data_dir.join(QUEUE_ORDER_FILE), raw);
        }
    }

    fn clear_queue_order(&self) {
        let _ = std::fs::remove_file(self.data_dir.join(QUEUE_ORDER_FILE));
    }

    fn set_liked(&self, station_id: Option<&str>, liked: bool) -> Result<bool, String> {
        let found = station_id.and_then(|id| self.catalogs.shelf.lock().unwrap().station(id.trim()).cloned());
        let favs = {
            let mut st = self.state.lock().unwrap();
            let target_id = station_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| st.current_id.clone())
                .ok_or("Сначала включите станцию.")?;
            let station = st.station(&target_id).cloned().or(found).ok_or("Станция не найдена.")?;
            if liked {
                st.favorites.insert(target_id);
                st.admit(&station);
            } else {
                st.favorites.remove(&target_id);
            }
            st.favorites.clone()
        };
        self.save_favorites(&favs);
        self.save_guests();
        Ok(liked)
    }

    fn render_live_page(&self, values: &Value) -> Value {
        let st = self.state.lock().unwrap();
        let mut names: Vec<String> = values["stations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if names.is_empty() {
            names = st.stations.iter().map(|s| s.name.clone()).collect();
        }
        let hint = if names.is_empty() {
            "Сначала добавьте станции в таблицу выше — их названия появятся здесь.".to_string()
        } else {
            let preview: Vec<&str> = names.iter().take(12).map(String::as_str).collect();
            let suffix = if names.len() > 12 {
                format!(" и ещё {}", names.len() - 12)
            } else {
                String::new()
            };
            format!("Доступно станций: {} ({}{}). Запускается по фразе «включи радио».", names.len(), preview.join(", "), suffix)
        };
        drop(st);
        let (report, tone) = self.catalog_report();
        json!({
            "fields": {
                "default_station": { "hint": hint },
                "catalogs": { "hint": if report.is_empty() { CATALOGS_HINT.to_string() } else { format!("{}\n{CATALOGS_GUIDE}", cut(&report, 320)) }, "tone": tone }
            }
        })
    }

    fn render_widget(&self) -> Value {
        let st = self.state.lock().unwrap();
        let cur = st.current();
        let (badge, accent) = match st.phase {
            Phase::Playing => ("Эфир", "ok"),
            Phase::Paused => ("Пауза", "warn"),
            Phase::Idle if !st.error.is_empty() => ("Ошибка", "bad"),
            Phase::Idle => ("Выкл", ""),
        };
        let mut blocks: Vec<Value> = Vec::new();
        if st.known().next().is_none() {
            blocks.push(json!({
                "type": "text",
                "text": "Список станций пуст. Добавьте станции в настройках плагина «Радио» или включите станцию из каталога в плеере.",
                "muted": true
            }));
            return json!({
                "title": "Радио",
                "badge": badge,
                "accent": accent,
                "blocks": blocks
            });
        }
        let main_val = cur.map_or("Не выбрана", |c| c.name.as_str());
        let playing = st.phase == Phase::Playing;
        let hint = if playing && !st.track.is_empty() {
            st.track.line()
        } else {
            st.error.clone()
        };
        blocks.push(json!({
            "type": "stat",
            "value": main_val,
            "label": if st.phase == Phase::Playing { "сейчас играет" } else { "станция" },
            "hint": hint,
            "tone": if st.phase == Phase::Playing { "ok" } else { "" }
        }));
        if playing {
            let album = [st.track.album.as_str(), st.track.year.as_str()]
                .into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(", ");
            let genre = cur.map(|c| c.genre.as_str()).filter(|g| !g.is_empty()).unwrap_or(&st.info.genre);
            let about: Vec<Value> = [("Альбом", album.as_str()), ("Жанр", genre), ("Качество", &st.info.quality())]
                .into_iter()
                .filter(|(_, value)| !value.is_empty())
                .map(|(label, value)| json!({ "label": label, "value": value }))
                .collect();
            if !about.is_empty() {
                blocks.push(json!({ "type": "list", "items": about }));
            }
        }
        let mut actions: Vec<Value> = Vec::new();
        if st.phase == Phase::Playing {
            actions.push(json!({ "label": "Пауза", "action": "pause", "primary": true }));
            actions.push(json!({ "label": "Стоп", "action": "stop", "danger": true }));
        } else {
            actions.push(json!({ "label": "Включить", "action": "play", "primary": true }));
        }
        if st.queue().len() > 1 {
            actions.push(json!({ "label": "Пред.", "action": "prev" }));
            actions.push(json!({ "label": "След.", "action": "next" }));
        }
        blocks.push(json!({ "type": "actions", "items": actions }));
        let mut quick: Vec<Value> = Vec::new();
        for s in st.queue().iter().take(6) {
            let is_cur = st.current_id.as_deref() == Some(s.id.as_str()) && st.phase == Phase::Playing;
            let fav = st.favorites.contains(&s.id);
            quick.push(json!({
                "label": s.name,
                "value": if is_cur { "▶" } else if fav { "★" } else { "" },
                "tone": if is_cur { "ok" } else { "" }
            }));
        }
        if !quick.is_empty() {
            blocks.push(json!({ "type": "list", "items": quick }));
        }
        json!({
            "title": "Радио",
            "subtitle": format!("Станций: {}", st.stations.len()),
            "badge": badge,
            "accent": accent,
            "blocks": blocks
        })
    }

    fn handle_music(&self, params: &Value) -> Value {
        let op = params["op"].as_str().unwrap_or("");
        let args = &params["args"];
        if !matches!(op, "state" | "snapshot" | "library" | "playlist_items") {
            let (phase, cur_id) = {
                let st = self.state.lock().unwrap();
                (st.phase, st.current_id.clone())
            };
            eprintln!("radio: music op={op} args={args} phase={phase:?} cur={cur_id:?}");
        }
        let ok = |val: Value| json!({ "value": val, "state": self.remote_state() });
        let err = |msg: String| json!({ "error": msg, "state": self.remote_state() });

        match op {
            "state" => ok(self.remote_state()),
            "snapshot" => ok(self.build_snapshot()),
            "library" => {
                let st = self.state.lock().unwrap();
                let liked_count = st.liked().count();
                let mut playlists = Vec::new();
                if !st.stations.is_empty() {
                    playlists.push(json!({
                        "ID": "stations",
                        "Title": "Мои станции",
                        "Author": "Радио",
                        "Count": st.stations.len(),
                        "Generated": false
                    }));
                }
                drop(st);
                let shelf = self.catalogs.shelf.lock().unwrap();
                for catalog in &shelf.catalogs {
                    playlists.extend(catalog.lists.iter().map(|list| json!({
                        "ID": list.id,
                        "Title": list.name,
                        "Author": catalog.name,
                        "Count": shelf.lists.get(&list.id).map(Vec::len),
                        "Generated": catalog.community
                    })));
                }
                drop(shelf);
                ok(json!({
                    "liked": liked_count > 0,
                    "liked_count": liked_count,
                    "sections": [],
                    "playlists": playlists,
                    "albums": [],
                    "artists": []
                }))
            }
            "playlist_items" => {
                let id = args["id"].as_str().unwrap_or("");
                if id.starts_with("gh:") {
                    let shelf = self.catalogs.shelf.lock().unwrap();
                    let (Some(list), Some(stations)) = (shelf.list(id), shelf.lists.get(id)) else {
                        drop(shelf);
                        return err("Не удалось открыть список станций.".into());
                    };
                    let items: Vec<Value> = stations.iter().map(station_to_track).collect();
                    let title = list.name.clone();
                    drop(shelf);
                    return ok(json!({ "title": title, "items": items, "tracks": items }));
                }
                let (title, items): (&str, Vec<Value>) = {
                    let st = self.state.lock().unwrap();
                    if id == "liked" {
                        (
                            "Избранные станции",
                            st.liked().map(station_to_track).collect(),
                        )
                    } else {
                        (
                            "Мои станции",
                            st.stations.iter().map(station_to_track).collect(),
                        )
                    }
                };
                ok(json!({ "title": title, "items": items, "tracks": items }))
            }
            "like" => {
                let liked = args["liked"].as_bool().unwrap_or(true);
                match self.set_liked(args["id"].as_str(), liked) {
                    Ok(v) => ok(json!({ "liked": v })),
                    Err(e) => err(e),
                }
            }
            "dislike" | "unlike" => match self.set_liked(args["id"].as_str(), false) {
                Ok(v) => ok(json!({ "liked": v })),
                Err(e) => err(e),
            },
            "play_liked" => {
                let idx = args["index"].as_u64().unwrap_or(0) as usize;
                let fav_list: Vec<Station> = {
                    let st = self.state.lock().unwrap();
                    st.liked().cloned().collect()
                };
                let Some(station) = fav_list.get(idx).or_else(|| fav_list.first()).cloned() else {
                    return err("В избранном пока нет станций. Поставьте лайк любой станции.".into());
                };
                match self.start_station(station.clone()) {
                    Ok(()) => ok(station_to_track(&station)),
                    Err(e) => err(e),
                }
            }
            "play_playlist" => {
                let idx = args["index"].as_u64().unwrap_or(0) as usize;
                let from = {
                    let shelf = self.catalogs.shelf.lock().unwrap();
                    let asked = norm(args["query"].as_str().unwrap_or(""));
                    shelf.lists.get(args["id"].as_str().unwrap_or("")).cloned().or_else(|| {
                        let list = shelf.catalogs.iter().flat_map(|c| &c.lists).find(|l| catalog::list_fits(l, &asked))?;
                        shelf.lists.get(&list.id).cloned()
                    })
                };
                if let Some(stations) = from {
                    let Some(station) = stations.get(idx).or_else(|| stations.first()).cloned() else {
                        return err("В списке нет станций.".into());
                    };
                    return match self.start_from(station.clone(), stations) {
                        Ok(()) => ok(station_to_track(&station)),
                        Err(e) => err(e),
                    };
                }
                let target = self.state.lock().unwrap().stations.get(idx).cloned();
                let Some(station) = target else {
                    return err("Список станций пуст.".into());
                };
                match self.start_station(station.clone()) {
                    Ok(()) => ok(station_to_track(&station)),
                    Err(e) => err(e),
                }
            }
            "search" => {
                let q = args["query"].as_str().unwrap_or("").trim();
                let items: Vec<Value> = {
                    let st = self.state.lock().unwrap();
                    if q.is_empty() {
                        st.stations.iter().map(station_to_track).collect()
                    } else if let Some((found, _, score, _)) = find_station(&st.stations, q)
                        && score >= 20
                    {
                        vec![station_to_track(&found)]
                    } else {
                        vec![]
                    }
                };
                let mut items = items;
                if !q.is_empty() {
                    let (shelf, asked) = (self.catalogs.shelf.lock().unwrap(), norm(q));
                    let mut found: Vec<(i32, &Station)> = shelf.lists.values().flatten().map(|s| (catalog::fit(s, &asked), s)).filter(|(score, _)| *score > 0).collect();
                    found.sort_by_key(|(score, s)| (std::cmp::Reverse(*score), s.name.len(), s.id.as_str()));
                    found.dedup_by_key(|(_, s)| s.id.as_str());
                    items.extend(found.into_iter().take(50).map(|(_, s)| station_to_track(s)));
                }
                ok(json!(items))
            }
            "play" => {
                let q = args["query"].as_str().unwrap_or("").trim();
                let target = if args["autoplay"] == true || is_generic_radio_query(q) {
                    self.pick_default()
                } else {
                    let st = self.state.lock().unwrap();
                    find_station(&st.stations, q)
                        .filter(|(_, _, sc, _)| *sc >= 20)
                        .map(|(s, _, _, _)| s)
                };
                // Точное название из каталога важнее отдалённо похожей своей станции.
                let close = target.as_ref().is_some_and(|s| args["autoplay"] == true || is_generic_radio_query(q)
                    || find_station(std::slice::from_ref(s), q).is_some_and(|(_, _, score, _)| score >= 65));
                let named = if close { None } else {
                    self.state.lock().unwrap().guests.iter().find(|s| catalog::fit(s, &norm(q)) >= 2).cloned().map(|s| (s, Vec::new()))
                        .or_else(|| self.catalogs.shelf.lock().unwrap().named(q, target.is_some()))
                };
                if let Some((station, line)) = named {
                    return match self.start_from(station.clone(), line) {
                        Ok(()) => ok(station_to_track(&station)),
                        Err(e) => err(e),
                    };
                }
                let Some(station) = target else {
                    return err("Станция не найдена. Проверьте список в настройках плагина.".into());
                };
                match self.start_station(station.clone()) {
                    Ok(()) => ok(station_to_track(&station)),
                    Err(e) => err(e),
                }
            }
            "play_id" => {
                let id = args["id"].as_str().unwrap_or("").trim();
                let (from, line) = {
                    let shelf = self.catalogs.shelf.lock().unwrap();
                    (shelf.station(id).cloned(), shelf.holding(id).cloned().unwrap_or_default())
                };
                let target = self.state.lock().unwrap().station(id).cloned().or(from);
                let Some(station) = target else {
                    return err("Станция не найдена.".into());
                };
                match self.start_from(station.clone(), line) {
                    Ok(()) => ok(station_to_track(&station)),
                    Err(e) => err(e),
                }
            }
            "pause" => {
                self.halt(true);
                ok(self.remote_state())
            }
            "resume" => {
                let Some(station) = self.pick_current_or_default() else {
                    return err("Список станций пуст.".into());
                };
                match self.start_station(station.clone()) {
                    Ok(()) => ok(station_to_track(&station)),
                    Err(e) => err(e),
                }
            }
            "stop" => {
                self.halt(false);
                ok(self.remote_state())
            }
            "next" => match self.step(1) {
                Ok(station) => ok(station_to_track(&station)),
                Err(e) => err(e),
            },
            "prev" | "previous" => match self.step(-1) {
                Ok(station) => ok(station_to_track(&station)),
                Err(e) => err(e),
            },
            "queue_move" => {
                let (Some(index), Some(to), Some(expected), Some(target)) = (
                    args["index"].as_u64(),
                    args["to"].as_u64(),
                    args["expected"].as_str(),
                    args["target"].as_str(),
                ) else {
                    return err("Укажите обе позиции и идентификаторы станций.".into());
                };
                let saved = {
                    let mut st = self.state.lock().unwrap();
                    if !st.line.is_empty() {
                        return err("Порядок станций каталога менять нельзя.".into());
                    }
                    let cur = st.current_id.clone();
                    match reorder_next_stations(
                        &mut st.stations,
                        cur.as_deref(),
                        index as usize,
                        to as usize,
                        expected,
                        target,
                    ) {
                        Ok(changed) => {
                            if changed {
                                Some(st.stations.iter().map(|s| s.id.clone()).collect::<Vec<_>>())
                            } else {
                                None
                            }
                        }
                        Err(e) => return err(e),
                    }
                };
                if let Some(ids) = saved {
                    self.save_queue_order(&ids);
                }
                ok(self.build_snapshot())
            }
            "queue_play" => {
                let Some(index) = args["index"].as_u64() else {
                    return err("Неверный номер в очереди.".into());
                };
                let expected = args["expected"].as_str();
                let target = {
                    let st = self.state.lock().unwrap();
                    resolve_next_station(st.queue(), st.current_id.as_deref(), index as usize, expected)
                };
                let station = match target {
                    Ok(s) => s,
                    Err(e) => return err(e),
                };
                match self.start_station(station.clone()) {
                    Ok(()) => ok(station_to_track(&station)),
                    Err(e) => err(e),
                }
            }
            "unqueue" | "queue_remove" => {
                err("Удалять и добавлять станции можно в настройках плагина «Радио».".into())
            }
            _ => ok(self.remote_state()),
        }
    }
}

/// Записать новость из потока. `true` — изменилось то, что видно в плеере.
fn apply_event(st: &mut State, event: Event) -> bool {
    match event {
        Event::Track(mut track) => {
            if let Some(station) = st.current()
                && names_station(&track, station, &st.info)
            {
                track = Track::default();
            }
            if st.track == track {
                return false;
            }
            eprintln!("radio: трек -> {:?}", track.line());
            st.track = track;
            true
        }
        Event::Info(info) => {
            let codec = std::mem::take(&mut st.info.codec);
            let genre_changed = st.info.genre != info.genre;
            st.info = Info { codec, ..info };
            genre_changed
        }
        Event::Codec(codec) => {
            st.info.codec = codec;
            false
        }
    }
}

fn build_remote_from_arc(state: &Arc<Mutex<State>>) -> Value {
    let st = state.lock().unwrap();
    let active = st.phase != Phase::Idle;
    let current = st.current();
    let status = match (st.phase, current) {
        (Phase::Playing, Some(cur)) => playing_status(cur, &st.track),
        (Phase::Paused, Some(cur)) => format!("На паузе «{}»", cur.name),
        _ if !st.error.is_empty() => st.error.clone(),
        _ => "Сейчас ничего не играет".into(),
    };
    let cur = if active {
        current
            .map(|c| on_air(c, &st.track, &st.info))
            .unwrap_or_else(empty_track)
    } else {
        empty_track()
    };
    json!({
        "playing": st.phase == Phase::Playing,
        "active": active,
        "paused": st.phase == Phase::Paused,
        "mixed": true,
        "proposal": false,
        "personal_search": false,
        "repeat": false,
        "cur": cur,
        "pos": if active { (st.pos * 10.0).round() / 10.0 } else { 0.0 },
        "status": status
    })
}

impl Plugin for RadioPlugin {
    fn tools(&self) -> Vec<Value> {
        vec![json!({
            "type": "function",
            "name": "radio_rs_list_stations",
            "description": "Возвращает список настроенных пользователем интернет-радиостанций (названия, синонимы и жанры) для плагина «Радио». Вызывай ТОЛЬКО если человек просит перечислить или выбрать станцию либо называет жанр/настроение. Если человек просто сказал «включи радио» без названия и жанра — НЕ вызывай этот инструмент и НЕ перечисляй станции, а СРАЗУ вызывай play_music с source=\"radio\" и query=\"радио\" (включится станция по умолчанию или последняя). Для конкретной станции из списка вызывай play_music с source=\"radio\" и query=\"<точное название станции>\".",
            "parameters": {
                "type": "object",
                "properties": {}
            }
        })]
    }

    fn configure(&self, settings: Map<String, Value>) {
        let vol = parse_radio_volume(&settings);
        self.radio_volume.store(vol.to_bits(), Ordering::Relaxed);
        self.update_effective_gain();
        {
            let (sources, wrong) = parse_sources(&settings);
            let community = settings.get("community") != Some(&Value::Bool(false));
            let mut shelf = self.catalogs.shelf.lock().unwrap();
            if shelf.sources != sources || shelf.community != community {
                *shelf = Shelf { sources, community, ..Shelf::default() };
            }
            shelf.wrong = wrong;
        }
        self.catalogs.warm();
        let next = parse_stations(&settings);
        let next_keys = station_keys(&next);
        let def = settings
            .get("default_station")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let (should_stop, order_reset) = {
            let mut st = self.state.lock().unwrap();
            let order_reset = next_keys != st.settings_keys;
            if order_reset {
                st.stations = next;
                st.settings_keys = next_keys;
            } else {
                let by_id: std::collections::HashMap<&str, &Station> =
                    next.iter().map(|s| (s.id.as_str(), s)).collect();
                for cur in &mut st.stations {
                    if let Some(updated) = by_id.get(cur.id.as_str()) {
                        cur.icon = updated.icon.clone();
                        cur.referer = updated.referer.clone();
                        cur.genre = updated.genre.clone();
                        cur.genre_norm = updated.genre_norm.clone();
                        cur.aliases = updated.aliases.clone();
                    }
                }
            }
            st.default_station = def;
            let stop = if let Some(id) = st.current_id.as_deref()
                && st.station(id).is_none()
            {
                st.current_id = None;
                st.phase != Phase::Idle
            } else {
                false
            };
            (stop, order_reset)
        };
        if order_reset {
            self.clear_queue_order();
        }
        if should_stop {
            self.halt(false);
            self.emit_state();
        }
    }

    fn stop(&self) {
        self.halt(false);
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let method = method.to_owned();
        Box::pin(async move {
            match method.as_str() {
                "volume" => {
                    if let Some(v) = params["v"].as_f64() {
                        let clamped = (v as f32).clamp(0.0, 1.0);
                        self.core_gain.store(clamped.to_bits(), Ordering::Relaxed);
                        self.update_effective_gain();
                    }
                    Ok(Value::Null)
                }
                "music" => {
                    if let Err(error) = self.prepare(&params).await {
                        return Ok(json!({ "error": error, "state": self.remote_state() }));
                    }
                    Ok(self.handle_music(&params))
                }
                "panel.page.render" => {
                    self.catalogs.load_catalogs(false).await;
                    Ok(self.render_live_page(&params["values"]))
                }
                "panel.widget.render" => Ok(self.render_widget()),
                "panel.widget.action" => {
                    let action = params["action"].as_str().unwrap_or("");
                    let msg = match action {
                        "play" => {
                            let Some(station) = self.pick_current_or_default() else {
                                return Err("Список радиостанций пуст.".into());
                            };
                            self.start_station(station.clone())?;
                            self.emit_state();
                            format!("Включил «{}»", station.name)
                        }
                        "pause" => {
                            self.halt(true);
                            self.emit_state();
                            "Пауза".into()
                        }
                        "stop" => {
                            self.halt(false);
                            self.emit_state();
                            "Остановлено".into()
                        }
                        "next" => {
                            let s = self.step(1)?;
                            self.emit_state();
                            format!("Включил «{}»", s.name)
                        }
                        "prev" => {
                            let s = self.step(-1)?;
                            self.emit_state();
                            format!("Включил «{}»", s.name)
                        }
                        _ => return Err(format!("Неизвестное действие виджета: {action}")),
                    };
                    let mut out = self.render_widget();
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert("message".into(), json!(msg));
                    }
                    Ok(out)
                }
                "panel.action" => {
                    let action = params["action"].as_str().unwrap_or("");
                    if action == "refresh-catalogs" {
                        self.catalogs.load_catalogs(true).await;
                        let (report, _) = self.catalog_report();
                        return Ok(json!({ "message": if report.is_empty() { "Каталогов пока нет. Добавьте репозиторий GitHub в таблицу «Каталоги станций».".to_string() } else { report } }));
                    }
                    if action != "check-stations" {
                        return Ok(json!({ "message": "Неизвестное действие." }));
                    }
                    let st = self.state.lock().unwrap();
                    if st.stations.is_empty() {
                        return Ok(json!({ "message": "Станций пока нет. Нажмите «Добавить станцию» и сохраните настройки." }));
                    }
                    let mut bad = Vec::new();
                    for s in &st.stations {
                        if let Err(e) = valid_stream_url(&s.url) {
                            bad.push(format!("{}: {e}", s.name));
                        }
                        if !s.icon.is_empty()
                            && let Err(e) = valid_icon_url(&s.icon)
                        {
                            bad.push(format!("{} (иконка): {e}", s.name));
                        }
                        if !s.referer.is_empty()
                            && let Err(e) = valid_icon_url(&s.referer)
                        {
                            bad.push(format!("{} (referer): {e}", s.name));
                        }
                    }
                    let msg = if bad.is_empty() {
                        format!(
                            "Проверено станций: {}. Формат всех ссылок корректен (прямые потоки и HLS .m3u8; без .m3u/.pls).",
                            st.stations.len()
                        )
                    } else {
                        format!("Найдено станций: {}. Проверьте: {}", st.stations.len(), bad.join("; "))
                    };
                    Ok(json!({ "message": msg }))
                }
                "command" => {
                    let q = norm(params.as_str().unwrap_or(""));
                    if q.is_empty() {
                        return Ok(Value::Null);
                    }
                    eprintln!("radio: command={q:?}");
                    if matches!(
                        q.as_str(),
                        "выключи радио" | "останови радио" | "стоп радио" | "отключи радио"
                    ) {
                        let active = self.state.lock().unwrap().phase != Phase::Idle;
                        if active {
                            self.halt(false);
                            return Ok(json!({
                                "handled": true,
                                "answer": "Выключил радио.",
                                "state": self.remote_state()
                            }));
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(
                        q.as_str(),
                        "следующая станция" | "следующее радио" | "другая станция"
                    ) {
                        let active = self.state.lock().unwrap().phase != Phase::Idle;
                        if active {
                            return Ok(match self.step(1) {
                                Ok(s) => json!({
                                    "handled": true,
                                    "answer": format!("Включаю {}.", s.name),
                                    "state": self.remote_state()
                                }),
                                Err(e) => json!({ "handled": true, "answer": e, "state": self.remote_state() }),
                            });
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(q.as_str(), "предыдущая станция" | "предыдущее радио") {
                        let active = self.state.lock().unwrap().phase != Phase::Idle;
                        if active {
                            return Ok(match self.step(-1) {
                                Ok(s) => json!({
                                    "handled": true,
                                    "answer": format!("Включаю {}.", s.name),
                                    "state": self.remote_state()
                                }),
                                Err(e) => json!({ "handled": true, "answer": e, "state": self.remote_state() }),
                            });
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(
                        q.as_str(),
                        "какая станция играет" | "что за радио играет" | "какое радио играет" | "что играет на радио"
                    ) {
                        let st = self.state.lock().unwrap();
                        if st.phase == Phase::Playing
                            && let Some(cur) = st.current()
                        {
                            let reply = if !st.track.is_empty() {
                                format!("{}.", playing_status(cur, &st.track))
                            } else {
                                format!("Сейчас играет {}.", cur.name)
                            };
                            return Ok(json!(reply));
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(
                        q.as_str(),
                        "продолжи"
                            | "продолжай"
                            | "продолжить"
                            | "играй"
                            | "возобнови"
                            | "возобнови радио"
                            | "продолжи радио"
                            | "продолжи воспроизведение"
                            | "сними с паузы"
                            | "сними паузу"
                    ) {
                        let can_resume = {
                            let st = self.state.lock().unwrap();
                            st.phase == Phase::Paused && st.current_id.is_some()
                        };
                        if can_resume {
                            let Some(station) = self.pick_current_or_default() else {
                                return Ok(json!("Список радиостанций пуст."));
                            };
                            return Ok(match self.start_station(station.clone()) {
                                Ok(()) => json!({
                                    "handled": true,
                                    "answer": format!("Продолжаю {}.", station.name),
                                    "state": self.remote_state()
                                }),
                                Err(e) => json!(e),
                            });
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(
                        q.as_str(),
                        "лайк"
                            | "поставь лайк"
                            | "нравится"
                            | "мне нравится"
                            | "добавь в избранное"
                            | "добавь станцию в избранное"
                            | "лайк станции"
                            | "поставь лайк станции"
                    ) {
                        let active = self.state.lock().unwrap().phase != Phase::Idle;
                        if active {
                            return Ok(match self.set_liked(None, true) {
                                Ok(_) => {
                                    self.emit_state();
                                    json!({
                                        "handled": true,
                                        "answer": "Добавил станцию в избранное.",
                                        "state": self.remote_state()
                                    })
                                }
                                Err(e) => json!({ "handled": true, "answer": e, "state": self.remote_state() }),
                            });
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(
                        q.as_str(),
                        "дизлайк"
                            | "убери лайк"
                            | "удали лайк"
                            | "не нравится"
                            | "удали из избранного"
                            | "убери из избранного"
                            | "убери станцию из избранного"
                    ) {
                        let active = self.state.lock().unwrap().phase != Phase::Idle;
                        if active {
                            return Ok(match self.set_liked(None, false) {
                                Ok(_) => {
                                    self.emit_state();
                                    json!({
                                        "handled": true,
                                        "answer": "Убрал станцию из избранного.",
                                        "state": self.remote_state()
                                    })
                                }
                                Err(e) => json!({ "handled": true, "answer": e, "state": self.remote_state() }),
                            });
                        }
                        return Ok(Value::Null);
                    }
                    if matches!(
                        q.as_str(),
                        "включи радио" | "поставь радио" | "запусти радио"
                    ) {
                        let Some(station) = self.pick_default() else {
                            return Ok(json!("Список радиостанций пуст. Добавьте станции в настройках плагина."));
                        };
                        return Ok(match self.start_station(station.clone()) {
                            Ok(()) => json!({
                                "handled": true,
                                "answer": format!("Включаю {}.", station.name),
                                "state": self.remote_state()
                            }),
                            Err(e) => json!(e),
                        });
                    }
                    for prefix in [
                        "включи радио ",
                        "поставь радио ",
                        "запусти радио ",
                        "включи станцию ",
                        "поставь станцию ",
                        "радио ",
                    ] {
                        if let Some(rest) = q.strip_prefix(prefix) {
                            let found = {
                                let st = self.state.lock().unwrap();
                                find_station(&st.stations, rest)
                            };
                            let named = match found {
                                Some((station, _, _, true)) => Some((station, Vec::new())),
                                _ => {
                                    let liked = self.state.lock().unwrap().liked().find(|s| catalog::fit(s, rest) >= 2).cloned();
                                    liked.map(|s| (s, Vec::new())).or_else(|| self.catalogs.shelf.lock().unwrap().named(rest, true))
                                }
                            };
                            if let Some((station, line)) = named {
                                return Ok(match self.start_from(station.clone(), line) {
                                    Ok(()) => json!({
                                        "handled": true,
                                        "answer": format!("Включаю {}.", station.name),
                                        "state": self.remote_state()
                                    }),
                                    Err(e) => json!(e),
                                });
                            }
                        }
                    }
                    Ok(Value::Null)
                }
                "tool" => {
                    let name = params["name"].as_str().unwrap_or("");
                    match name {
                        "radio_rs_list_stations" => Ok(json!(self.format_list_for_llm())),
                        _ => Err(format!("Неизвестный инструмент: {name}")),
                    }
                }
                _ => Ok(Value::Null),
            }
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    serve_rpc(|init, host| Ok(Box::new(RadioPlugin::new(&init.settings, host)))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stations() -> Vec<Station> {
        vec![
            Station {
                id: "st-alpha".into(),
                name: "Alpha".into(),
                name_norm: norm("Alpha"),
                url: "https://stream.example.com/alpha-128-mp3".into(),
                icon: String::new(),
                referer: String::new(),
                genre: String::new(),
                genre_norm: String::new(),
                aliases: Vec::new(),
            },
            Station {
                id: "st-beta".into(),
                name: "Beta Station".into(),
                name_norm: norm("Beta Station"),
                url: "https://stream.example.com/beta-128-mp3".into(),
                icon: "https://example.com/beta.png".into(),
                referer: String::new(),
                genre: String::new(),
                genre_norm: String::new(),
                aliases: Vec::new(),
            },
        ]
    }

    #[test]
    fn resume_prefers_current_station_over_default() {
        let stations = sample_stations();
        assert_eq!(
            pick_resume_station(&stations, Some("st-beta"), "Alpha").map(|s| s.name),
            Some("Beta Station".into())
        );
        assert_eq!(
            pick_default_station(&stations, Some("st-beta"), "Alpha").map(|s| s.name),
            Some("Alpha".into())
        );
    }

    #[test]
    fn resume_falls_back_to_default_when_current_missing() {
        let stations = sample_stations();
        assert_eq!(
            pick_resume_station(&stations, None, "Alpha").map(|s| s.name),
            Some("Alpha".into())
        );
        assert_eq!(
            pick_resume_station(&stations, Some("st-removed"), "Alpha").map(|s| s.name),
            Some("Alpha".into())
        );
    }

    #[test]
    fn generic_radio_queries_trigger_default_station() {
        assert!(is_generic_radio_query(""));
        assert!(is_generic_radio_query("радио"));
        assert!(is_generic_radio_query("Интернет-радио"));
        assert!(is_generic_radio_query("обычное радио"));
        assert!(!is_generic_radio_query("Beta Station"));
        assert!(!is_generic_radio_query("джаз"));
    }

    #[test]
    fn validates_and_exposes_station_icon_url() {
        assert_eq!(
            valid_icon_url(" https://example.com/logo.png ").as_deref(),
            Ok("https://example.com/logo.png")
        );
        assert_eq!(valid_icon_url("").as_deref(), Ok(""));
        assert!(valid_icon_url("javascript:alert(1)").is_err());
        assert!(valid_icon_url("ftp://example.com/a.png").is_err());
        assert!(valid_icon_url("https://user:pass@example.com/a.png").is_err());

        let settings: Map<String, Value> = serde_json::from_value(json!({
            "stations": [
                {
                    "name": "StationOne",
                    "url": "https://stream.example.com/live/96/playlist.m3u8",
                    "icon": "https://example.com/logo.png"
                },
                {
                    "name": "BadIcon",
                    "url": "https://example.com/stream.mp3",
                    "icon": "javascript:alert(1)"
                }
            ]
        }))
        .unwrap();
        let parsed = parse_stations(&settings);
        assert_eq!(parsed.len(), 2);
        assert_eq!(station_to_track(&parsed[0])["Art"], "https://example.com/logo.png");
        assert_eq!(station_to_track(&parsed[1])["Art"], "");
    }

    #[test]
    fn parses_and_clamps_radio_volume_setting() {
        let empty: Map<String, Value> = Map::new();
        assert!((parse_radio_volume(&empty) - 1.0).abs() < 1e-6);
        let half: Map<String, Value> = serde_json::from_value(json!({"volume": 50})).unwrap();
        assert!((parse_radio_volume(&half) - 0.5).abs() < 1e-6);
        let zero: Map<String, Value> = serde_json::from_value(json!({"volume": 0})).unwrap();
        assert!((parse_radio_volume(&zero) - 0.0).abs() < 1e-6);
        let over: Map<String, Value> = serde_json::from_value(json!({"volume": 150})).unwrap();
        assert!((parse_radio_volume(&over) - 1.0).abs() < 1e-6);
        let under: Map<String, Value> = serde_json::from_value(json!({"volume": -20})).unwrap();
        assert!((parse_radio_volume(&under) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn parses_optional_station_referer() {
        let settings: Map<String, Value> = serde_json::from_value(json!({
            "stations": [
                {
                    "name": "ExampleRef",
                    "url": "https://stream.example.com/hls/128.m3u8",
                    "referer": " https://example.com/ "
                },
                {
                    "name": "BadRef",
                    "url": "https://example.com/stream.mp3",
                    "referer": "javascript:alert(1)"
                }
            ]
        }))
        .unwrap();
        let parsed = parse_stations(&settings);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].referer, "https://example.com/");
        assert_eq!(parsed[1].referer, "");
    }

    fn four_stations() -> Vec<Station> {
        ["a", "b", "c", "d"]
            .into_iter()
            .map(|k| Station {
                id: format!("st-{k}"),
                name: k.to_ascii_uppercase(),
                name_norm: k.into(),
                url: format!("https://stream.example.com/{k}.mp3"),
                icon: String::new(),
                referer: String::new(),
                genre: String::new(),
                genre_norm: String::new(),
                aliases: Vec::new(),
            })
            .collect()
    }

    #[test]
    fn queue_move_reorders_circular_next_list_and_validates_ids() {
        let mut stations = four_stations();
        // Current is st-b -> next is [st-c, st-d, st-a].
        let changed = reorder_next_stations(&mut stations, Some("st-b"), 2, 0, "st-a", "st-c")
            .expect("reorder should succeed");
        assert!(changed);
        let ids: Vec<&str> = stations.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["st-b", "st-a", "st-c", "st-d"]);

        let (_, next_idx) = next_station_indices(&stations, Some("st-b"));
        let next_ids: Vec<&str> = next_idx.iter().map(|&i| stations[i].id.as_str()).collect();
        assert_eq!(next_ids, vec!["st-a", "st-c", "st-d"]);

        // Same position is a no-op.
        assert!(!reorder_next_stations(&mut stations, Some("st-b"), 1, 1, "st-c", "st-c").unwrap());

        // Stale IDs or out-of-range positions fail without mutating.
        assert!(reorder_next_stations(&mut stations, Some("st-b"), 0, 1, "st-wrong", "st-c").is_err());
        assert!(reorder_next_stations(&mut stations, Some("st-b"), 0, 5, "st-a", "st-d").is_err());
        let ids_after: Vec<&str> = stations.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids_after, vec!["st-b", "st-a", "st-c", "st-d"]);
    }

    #[test]
    fn queue_play_resolves_relative_to_current_and_checks_expected() {
        let stations = four_stations();
        // Current is st-c -> next is [st-d, st-a, st-b].
        let picked = resolve_next_station(&stations, Some("st-c"), 1, Some("st-a")).unwrap();
        assert_eq!(picked.id, "st-a");
        assert!(resolve_next_station(&stations, Some("st-c"), 1, Some("st-b")).is_err());
        assert!(resolve_next_station(&stations, Some("st-c"), 3, None).is_err());
    }

    #[test]
    fn saved_order_applies_and_appends_new_stations() {
        let stations = four_stations();
        let saved = vec!["st-d".into(), "st-missing".into(), "st-b".into()];
        let ordered = apply_saved_order(stations, &saved);
        let ids: Vec<&str> = ordered.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["st-d", "st-b", "st-a", "st-c"]);
    }

    #[test]
    fn remote_state_marks_mixed_true() {
        let state = Arc::new(Mutex::new(State {
            stations: sample_stations(),
            current_id: Some("st-alpha".into()),
            phase: Phase::Playing,
            ..State::default()
        }));
        let remote = build_remote_from_arc(&state);
        assert_eq!(remote["mixed"], true);
    }

    fn song() -> Track {
        Track { title: "Кукушка".into(), artist: "Кино".into(), album: "Чёрный альбом".into(), cover: "https://a.example/k.jpg".into(), ..Track::default() }
    }

    #[test]
    fn the_player_shows_the_song_and_keeps_the_station() {
        let st = &sample_stations()[1];
        let info = Info { genre: "Rock".into(), ..Info::default() };
        let fields = |v: Value| ["ID", "Title", "Author", "Album", "Art"].map(|k| v[k].as_str().unwrap().to_string());
        assert_eq!(fields(on_air(st, &song(), &info)), ["st-beta", "Кукушка", "Кино", "Чёрный альбом", "https://a.example/k.jpg"]);
        // Обложки и альбома в потоке нет: остаются иконка и название станции.
        let bare = Track { album: String::new(), cover: String::new(), ..song() };
        assert_eq!(fields(on_air(st, &bare, &info)), ["st-beta", "Кукушка", "Кино", "Beta Station", "https://example.com/beta.png"]);
        let news = Track::from_line("Новости часа");
        assert_eq!(fields(on_air(st, &news, &info))[1..3], ["Новости часа", "Beta Station"]);
        assert_eq!(fields(on_air(st, &Track::default(), &info))[1..3], ["Beta Station", "Rock"]);
        assert_eq!(playing_status(st, &song()), "Играет «Кукушка», исполнитель Кино, альбом «Чёрный альбом», станция «Beta Station»");
        assert_eq!(playing_status(st, &news), "Играет «Новости часа», станция «Beta Station»");
        assert_eq!(playing_status(st, &Track::default()), "Играет «Beta Station»");
    }

    #[test]
    fn stream_news_change_the_state_once() {
        let mut st = State { stations: sample_stations(), current_id: Some("st-beta".into()), phase: Phase::Playing, ..State::default() };
        assert!(apply_event(&mut st, Event::Track(song())));
        assert!(!apply_event(&mut st, Event::Track(song())), "тот же тег приходит с каждым сегментом");
        assert!(!apply_event(&mut st, Event::Codec("AAC".into())));
        assert!(apply_event(&mut st, Event::Info(Info { name: "Beta FM 128k".into(), genre: "Rock".into(), bitrate: 128, ..Info::default() })));
        assert_eq!(st.info.quality(), "AAC, 128 кбит/с");
        // Вместо песни поток называет сам себя.
        assert!(apply_event(&mut st, Event::Track(Track::from_line("Beta FM 128k"))));
        assert!(st.track.is_empty());
        assert!(!apply_event(&mut st, Event::Track(Track::from_line("beta station"))));
    }
}
