//! Каталоги станций на GitHub: чужие списки `.m3u` и репозитории пользователей с `radio.json`.
//! Формат и инструкция — в docs/CATALOG.md.
use crate::{Station, meta, norm, parse_station, valid_icon_url, valid_stream_url};
use futures_util::{StreamExt, future::join_all, stream};
use jarvis_plugin_sdk::{Map, Value};
use std::{
    collections::HashSet,
    net::IpAddr,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use url::Url;

/// Тема репозитория, по которой каталоги находят друг друга.
pub const TOPIC: &str = "yajarvis-radio";
pub const MANIFEST: &str = "radio.json";
const MAX_LISTS: usize = 400;
const MAX_ENTRIES: usize = 1000;
const LIST_LIMIT: usize = 768 << 10;
const TREE_LIMIT: usize = 3 << 20;
/// Сколько места на колонке занимает всё скачанное.
const CACHE_LIMIT: u64 = 3 << 20;
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Репозиторий, папка или файл на GitHub.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    owner: String,
    repo: String,
    /// `HEAD` — ветка по умолчанию.
    branch: String,
    path: String,
}

impl Source {
    /// `owner/repo`, `owner/repo/папка`, ссылка на репозиторий, папку, файл или raw.githubusercontent.com.
    pub fn parse(raw: &str) -> Result<Self, String> {
        const HELP: &str = "укажите репозиторий GitHub: владелец/название или ссылку";
        let raw = raw.trim().trim_end_matches('/');
        let (host, path) = match Url::parse(raw) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => (url.host_str().unwrap_or("").to_lowercase(), percent_decoded(url.path())),
            Ok(_) => return Err(HELP.into()),
            Err(_) => ("github.com".into(), raw.strip_prefix("github.com/").unwrap_or(raw).to_string()),
        };
        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.len() < 2 || parts.iter().any(|p| matches!(*p, "." | "..")) {
            return Err(HELP.into());
        }
        let (owner, repo) = (parts[0].to_string(), parts[1].trim_end_matches(".git").to_string());
        let word = |s: &str, extra: &str| !s.is_empty() && s.len() <= 100 && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
        if !word(&owner, "-") || !word(&repo, "-_.") {
            return Err(HELP.into());
        }
        parts.drain(..2);
        let branch = match host.as_str() {
            "github.com" | "www.github.com" if parts.len() >= 2 && matches!(parts[0], "tree" | "blob" | "raw") => parts.drain(..2).nth(1),
            "github.com" | "www.github.com" => None,
            "raw.githubusercontent.com" if parts.starts_with(&["refs", "heads"]) => parts.drain(..3.min(parts.len())).nth(2),
            "raw.githubusercontent.com" if !parts.is_empty() => Some(parts.remove(0)),
            _ => return Err("каталоги берутся только с github.com".into()),
        };
        Ok(Self { owner, repo, branch: branch.unwrap_or("HEAD").into(), path: parts.join("/") })
    }

    pub fn label(&self) -> String {
        let path = if self.path.is_empty() { String::new() } else { format!("/{}", self.path) };
        format!("{}/{}{path}", self.owner, self.repo)
    }

    fn same_repo(&self, other: &Self) -> bool {
        self.owner.eq_ignore_ascii_case(&other.owner) && self.repo.eq_ignore_ascii_case(&other.repo)
    }

    fn raw_url(&self, base: &str, file: &str) -> String {
        joined(base, [&self.owner, &self.repo, &self.branch].map(String::as_str).into_iter().chain(file.split('/')))
    }

    fn tree_url(&self, base: &str) -> String {
        let at = if self.path.is_empty() { self.branch.clone() } else { format!("{}:{}", self.branch, self.path) };
        joined(base, ["repos", &self.owner, &self.repo, "git", "trees", &at]) + "?recursive=1"
    }
}

fn joined<'a>(base: &str, parts: impl IntoIterator<Item = &'a str>) -> String {
    let Ok(mut url) = Url::parse(base) else { return String::new() };
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty().extend(parts.into_iter().filter(|p| !p.is_empty()));
    }
    url.to_string()
}

fn percent_decoded(path: &str) -> String {
    let (raw, mut out, mut i) = (path.as_bytes(), Vec::new(), 0);
    while i < raw.len() {
        let hex = raw.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(byte) if raw[i] == b'%' => {
                out.push(byte);
                i += 3;
            }
            _ => {
                out.push(raw[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Один список каталога, в библиотеке плеера — плейлист.
#[derive(Clone, Debug, PartialEq)]
pub struct List {
    pub id: String,
    pub name: String,
    /// Путь от корня репозитория.
    file: String,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Catalog {
    pub name: String,
    pub source: Source,
    /// Нашёлся сам, по теме репозитория.
    pub community: bool,
    pub lists: Vec<List>,
}

pub fn hash(text: &str) -> String {
    let h = text.bytes().fold(14695981039346656037u64, |h, b| (h ^ u64::from(b)).wrapping_mul(1099511628211));
    format!("{h:016x}")
}

fn is_list(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    [".m3u", ".m3u8", ".pls"].iter().any(|ext| low.ends_with(ext))
}

fn list(source: &Source, file: &str, name: String) -> List {
    List { id: format!("gh:{}", hash(&format!("{}/{}@{}/{file}", source.owner, source.repo, source.branch))), name, file: file.into(), source: source.clone() }
}

/// Название списка по имени файла: `countries/ru.m3u` — «Россия», `hard_rock.m3u` — «Hard rock».
fn list_name(path: &str) -> String {
    const COUNTRIES: &str = "ru Россия|by Беларусь|ua Украина|kz Казахстан|am Армения|az Азербайджан|ge Грузия|kg Киргизия|md Молдавия|uz Узбекистан|\
        lv Латвия|lt Литва|ee Эстония|de Германия|fr Франция|it Италия|es Испания|pt Португалия|gb Великобритания|uk Великобритания|ie Ирландия|\
        nl Нидерланды|be Бельгия|ch Швейцария|at Австрия|pl Польша|cz Чехия|sk Словакия|hu Венгрия|ro Румыния|bg Болгария|rs Сербия|hr Хорватия|\
        gr Греция|tr Турция|il Израиль|se Швеция|no Норвегия|fi Финляндия|dk Дания|is Исландия|us США|ca Канада|mx Мексика|br Бразилия|\
        ar Аргентина|jp Япония|cn Китай|kr Южная Корея|in Индия|th Таиланд|vn Вьетнам|ae ОАЭ|eg Египет|za ЮАР|au Австралия|nz Новая Зеландия";
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    if let Some(country) = COUNTRIES.split('|').filter_map(|c| c.trim().split_once(' ')).find(|(code, _)| stem.eq_ignore_ascii_case(code)) {
        return country.1.into();
    }
    let words = stem.replace(['_', '-'], " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = words.chars();
    chars.next().map_or_else(|| file.into(), |first| first.to_uppercase().chain(chars).collect())
}

fn text<'a>(obj: &'a Value, key: &str) -> &'a str {
    obj[key].as_str().unwrap_or("").trim()
}

/// `radio.json`: сам список станций (так их выгружает плагин), или название с `stations` и `lists`.
fn from_manifest(source: &Source, raw: &[u8]) -> Result<Catalog, String> {
    let value: Value = serde_json::from_slice(raw).map_err(|e| format!("{MANIFEST}: {e}"))?;
    let at = |file: &str| if source.path.is_empty() { file.to_string() } else { format!("{}/{file}", source.path) };
    let name = match text(&value, "name") {
        "" => source.repo.clone(),
        name => name.chars().take(80).collect(),
    };
    let mut lists = Vec::new();
    if value.is_array() || value["stations"].as_array().is_some_and(|s| !s.is_empty()) {
        lists.push(list(source, &at(MANIFEST), name.clone()));
    }
    for item in value["lists"].as_array().into_iter().flatten().take(MAX_LISTS) {
        let file = item.as_str().unwrap_or_else(|| text(item, "file")).trim_start_matches("./");
        let known = is_list(file) || file.to_ascii_lowercase().ends_with(".json");
        if !known || file.split('/').any(|p| p.is_empty() || p == "..") {
            continue;
        }
        let title = Some(text(item, "name")).filter(|n| !n.is_empty()).map_or_else(|| list_name(file), |n| n.chars().take(80).collect());
        lists.push(list(source, &at(file), title));
    }
    if lists.is_empty() {
        return Err(format!("в {MANIFEST} нет ни станций, ни списков"));
    }
    Ok(Catalog { name, source: source.clone(), community: false, lists })
}

/// Обычный репозиторий со списками: берём все, что нашлись.
fn from_tree(source: &Source, raw: &[u8]) -> Result<Catalog, String> {
    let value: Value = serde_json::from_slice(raw).map_err(|e| format!("ответ GitHub: {e}"))?;
    let mut files: Vec<&str> = value["tree"].as_array().into_iter().flatten()
        .filter(|f| f["type"] == "blob" && f["size"].as_u64().is_none_or(|n| n <= LIST_LIMIT as u64))
        .filter_map(|f| f["path"].as_str()).filter(|p| is_list(p)).collect();
    files.sort_unstable();
    // В одном репозитории тот же список бывает и `.m3u`, и `.pls`.
    let mut stems = HashSet::new();
    files.retain(|f| stems.insert(f.rsplit_once('.').map_or(*f, |(stem, _)| stem).to_ascii_lowercase()));
    let lists: Vec<List> = files.into_iter().take(MAX_LISTS).map(|file| {
        let full = if source.path.is_empty() { file.to_string() } else { format!("{}/{file}", source.path) };
        list(source, &full, list_name(file))
    }).collect();
    if lists.is_empty() {
        return Err("списков .m3u здесь нет".into());
    }
    Ok(Catalog { name: source.label(), source: source.clone(), community: false, lists })
}

/// Станции из чужого файла не должны обращаться к устройствам дома.
fn public_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else { return false };
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']).to_lowercase();
    if host == "localhost" || !host.contains(['.', ':']) || [".local", ".lan", ".internal", ".home", ".arpa"].iter().any(|end| host.ends_with(end)) {
        return false;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast()
            || ip.octets()[0] == 0 || ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1])),
        Ok(IpAddr::V6(ip)) => !(ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.to_ipv4_mapped().is_some() || matches!(ip.segments()[0] & 0xFE00, 0xFC00 | 0xFE00)),
        Err(_) => true,
    }
}

/// Станции одного файла: `.m3u`, `.pls` или JSON с теми же полями, что в настройках плагина.
pub fn parse_list(file: &str, raw: &[u8]) -> Vec<Station> {
    let low = file.to_ascii_lowercase();
    let rows = if low.ends_with(".json") {
        let value: Value = serde_json::from_slice(raw).unwrap_or_default();
        let rows = if value.is_array() { value } else { value["stations"].clone() };
        rows.as_array().into_iter().flatten().filter_map(Value::as_object).cloned().collect()
    } else if low.ends_with(".pls") {
        pls_rows(&meta::decode(raw))
    } else {
        m3u_rows(&meta::decode(raw))
    };
    let mut seen = HashSet::new();
    rows.iter()
        .filter_map(|row: &Map<String, Value>| parse_station(row, |_, url| format!("gh-{}", hash(url))))
        .filter(|st| valid_stream_url(&st.url).is_ok() && public_url(&st.url) && seen.insert(st.url.clone()))
        .map(|mut st| {
            // Своим `id` чужой файл мог бы подменить станцию из настроек.
            st.id = format!("gh-{}", hash(&st.url));
            if !public_url(&st.icon) {
                st.icon.clear();
            }
            st
        })
        .take(MAX_ENTRIES)
        .collect()
}

fn row(name: &str, url: &str, icon: &str, genre: &str) -> Map<String, Value> {
    [("name", name), ("url", url), ("icon", icon), ("genre", genre)].into_iter().map(|(k, v)| (k.to_string(), Value::from(v))).collect()
}

fn m3u_rows(body: &str) -> Vec<Map<String, Value>> {
    let mut out = Vec::new();
    let (mut name, mut icon, mut genre, mut group) = (String::new(), String::new(), String::new(), String::new());
    for line in body.trim_start_matches('\u{feff}').lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            let mut quoted = false;
            let comma = info.char_indices().find(|&(_, c)| {
                quoted ^= c == '"';
                c == ',' && !quoted
            });
            let (attrs, title) = comma.map_or((info, ""), |(at, _)| (&info[..at], &info[at + 1..]));
            let attr = |key: &str| meta::attr(attrs, key).unwrap_or("").trim().to_string();
            name = station_name(title);
            if name.is_empty() {
                name = attr("tvg-name");
            }
            icon = attr("tvg-logo");
            genre = attr("group-title");
        } else if let Some(value) = line.strip_prefix("#EXTGRP:") {
            group = value.trim().into();
        } else if let Some(value) = line.strip_prefix("#EXTIMG:") {
            icon = value.trim().into();
        } else if !line.starts_with('#') {
            let genre = if genre.is_empty() { &group } else { &genre };
            let genre = genre.split(';').map(str::trim).filter(|g| !g.is_empty()).take(4).collect::<Vec<_>>().join(", ");
            let title = if name.is_empty() { Url::parse(line).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default() } else { std::mem::take(&mut name) };
            out.push(row(&title, line, &valid_icon_url(&icon).unwrap_or_default(), &genre));
            (name, icon) = (String::new(), String::new());
        }
        if out.len() > MAX_ENTRIES * 2 {
            break;
        }
    }
    out
}

/// Сборщики списков дописывают к названию свои пометки.
fn station_name(raw: &str) -> String {
    let name = raw.trim().trim_start_matches("- ").trim();
    let name = name.strip_suffix(" Listen live").unwrap_or(name).trim();
    name.chars().filter(|c| !c.is_control()).take(100).collect()
}

fn pls_rows(body: &str) -> Vec<Map<String, Value>> {
    let value = |key: &str, n: &str| {
        let key = format!("{key}{n}=");
        body.lines().map(str::trim).find(|l| l.get(..key.len()).is_some_and(|head| head.eq_ignore_ascii_case(&key))).map(|l| l[key.len()..].trim())
    };
    (1..=200).map_while(|n| {
        let n = n.to_string();
        let url = value("File", &n)?;
        Some(row(&station_name(value("Title", &n).unwrap_or(url)), url, "", ""))
    }).collect()
}

/// Загрузка с GitHub: ответы лежат на диске сутки, без сети годится и старое.
pub struct Hub {
    client: reqwest::Client,
    api: String,
    raw: String,
    dir: PathBuf,
}

impl Hub {
    pub fn new(data: &Path) -> Self {
        Self::at(data, "https://api.github.com/", "https://raw.githubusercontent.com/")
    }

    fn at(data: &Path, api: &str, raw: &str) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(9))
            .user_agent("YaJarvis-Radio")
            .build()
            .unwrap_or_default();
        Self { client, api: api.into(), raw: raw.into(), dir: data.join("catalogs") }
    }

    /// `Ok(None)` — такого файла нет.
    async fn get(&self, url: &str, limit: usize, refresh: bool) -> Result<Option<Vec<u8>>, String> {
        let file = self.dir.join(hash(url));
        let stale = |raw: Vec<u8>| match raw.split_first() {
            Some((b'+', body)) => Some(body.to_vec()),
            _ => None,
        };
        let fresh = !refresh && std::fs::metadata(&file).and_then(|m| m.modified()).ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok()).is_some_and(|age| age < DAY);
        let cached = std::fs::read(&file).ok();
        if fresh && let Some(raw) = cached {
            return Ok(stale(raw));
        }
        let (body, keep) = match self.download(url, limit).await {
            Ok(Some(body)) => (Some(body), true),
            Ok(None) => (None, true),
            Err(error) => match cached {
                Some(raw) => (stale(raw), false),
                None => return Err(error),
            },
        };
        if keep {
            let _ = std::fs::create_dir_all(&self.dir);
            let mut raw = vec![if body.is_some() { b'+' } else { b'-' }];
            raw.extend_from_slice(body.as_deref().unwrap_or_default());
            let _ = std::fs::write(&file, raw);
            self.prune();
        }
        Ok(body)
    }

    async fn download(&self, url: &str, limit: usize) -> Result<Option<Vec<u8>>, String> {
        let response = self.client.get(url).send().await.map_err(|_| "GitHub не отвечает".to_string())?;
        match response.status().as_u16() {
            200 => {}
            404 | 422 => return Ok(None),
            403 | 429 => return Err("GitHub просит подождать: слишком много запросов за час".into()),
            code => return Err(format!("GitHub ответил кодом {code}")),
        }
        let mut body = Vec::new();
        let mut parts = response.bytes_stream();
        while let Some(part) = parts.next().await {
            body.extend_from_slice(&part.map_err(|_| "GitHub оборвал ответ".to_string())?);
            if body.len() > limit {
                return Err("слишком большой: укажите отдельную папку или файл".into());
            }
        }
        Ok(Some(body))
    }

    fn prune(&self) {
        let mut files: Vec<(SystemTime, u64, PathBuf)> = std::fs::read_dir(&self.dir).into_iter().flatten().flatten()
            .filter_map(|f| f.metadata().ok().and_then(|m| Some((m.modified().ok()?, m.len(), f.path())))).collect();
        files.sort();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        for (_, size, path) in files {
            if total <= CACHE_LIMIT {
                break;
            }
            let _ = std::fs::remove_file(path);
            total -= size;
        }
    }

    pub async fn open(&self, source: &Source, refresh: bool) -> Result<Catalog, String> {
        if is_list(&source.path) || source.path.to_ascii_lowercase().ends_with(".json") {
            let only = list(source, &source.path, list_name(&source.path));
            return Ok(Catalog { name: format!("{}/{}", source.owner, source.repo), source: source.clone(), community: false, lists: vec![only] });
        }
        if let Some(catalog) = self.manifest(source, refresh).await? {
            return catalog;
        }
        match self.get(&source.tree_url(&self.api), TREE_LIMIT, refresh).await? {
            Some(raw) => from_tree(source, &raw),
            None => Err("репозиторий или папка не найдены".into()),
        }
    }

    async fn manifest(&self, source: &Source, refresh: bool) -> Result<Option<Result<Catalog, String>>, String> {
        let file = if source.path.is_empty() { MANIFEST.to_string() } else { format!("{}/{MANIFEST}", source.path) };
        Ok(self.get(&source.raw_url(&self.raw, &file), LIST_LIMIT, refresh).await?.map(|raw| from_manifest(source, &raw)))
    }

    /// Каталоги, которые пользователи отметили темой `yajarvis-radio`.
    pub async fn community(&self, known: &[Source], refresh: bool) -> Vec<Catalog> {
        let url = format!("{}search/repositories?per_page=30&sort=stars&order=desc&q=topic%3A{TOPIC}+fork%3Afalse+archived%3Afalse", self.api);
        let found: Value = match self.get(&url, 1 << 20, refresh).await {
            Ok(Some(raw)) => serde_json::from_slice(&raw).unwrap_or_default(),
            _ => return Vec::new(),
        };
        let sources: Vec<Source> = found["items"].as_array().into_iter().flatten()
            .filter_map(|repo| Source::parse(text(repo, "full_name")).ok())
            .filter(|s| !known.iter().any(|k| k.same_repo(s))).collect();
        let opened = join_all(sources.iter().map(|s| self.manifest(s, refresh))).await;
        opened.into_iter().filter_map(|found| found.ok()??.ok()).map(|c| Catalog { community: true, ..c }).collect()
    }

    pub async fn stations(&self, list: &List, refresh: bool) -> Result<Vec<Station>, String> {
        let raw = self.get(&list.source.raw_url(&self.raw, &list.file), LIST_LIMIT, refresh).await?.ok_or("файл со станциями не найден")?;
        Ok(parse_list(&list.file, &raw))
    }

    /// Несколько списков разом, не больше четырёх загрузок одновременно.
    pub async fn many(&self, lists: Vec<List>) -> Vec<(List, Vec<Station>)> {
        stream::iter(lists).map(|list| async move {
            let stations = self.stations(&list, false).await.unwrap_or_default();
            (list, stations)
        }).buffer_unordered(4).filter(|(_, stations)| std::future::ready(!stations.is_empty())).collect().await
    }
}

/// Насколько станция подходит под сказанное название: 0 — не подходит.
pub fn fit(station: &Station, query: &str) -> i32 {
    let words: Vec<&str> = query.split_whitespace().filter(|w| !["радио", "станция", "станцию", "fm", "фм"].contains(w)).collect();
    if station.name_norm == query || station.aliases.iter().any(|a| a == query) {
        3
    } else if words.is_empty() {
        0
    } else if station.name_norm.split_whitespace().filter(|w| !["радио", "radio", "fm", "фм"].contains(w)).eq(words.iter().copied()) {
        2
    } else {
        i32::from(words.iter().all(|w| station.name_norm.split_whitespace().any(|n| n == *w)))
    }
}

pub fn list_fits(list: &List, query: &str) -> bool {
    !query.is_empty() && norm(&list.name) == query
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(raw: &str) -> Source {
        Source::parse(raw).unwrap()
    }

    #[test]
    fn understands_every_way_to_name_a_repository() {
        for raw in ["someone/radio-lists", "github.com/someone/radio-lists", "https://github.com/someone/radio-lists/", "https://github.com/someone/radio-lists.git"] {
            assert_eq!(source(raw).label(), "someone/radio-lists", "{raw}");
        }
        for raw in ["someone/lists/countries/ru.m3u", "https://github.com/someone/lists/blob/main/countries/ru.m3u", "https://raw.githubusercontent.com/someone/lists/main/countries/ru.m3u",
            "https://raw.githubusercontent.com/someone/lists/refs/heads/main/countries/ru.m3u"] {
            assert_eq!(source(raw).path, "countries/ru.m3u", "{raw}");
        }
        assert_eq!(source("https://github.com/someone/lists/tree/dev/%2Bchecked%2B/b").raw_url("https://raw.example/", "+checked+/b/a b.m3u"),
            "https://raw.example/someone/lists/dev/+checked+/b/a%20b.m3u");
        assert_eq!(source("someone/lists/countries").tree_url("https://api.example/"), "https://api.example/repos/someone/lists/git/trees/HEAD:countries?recursive=1");
        for bad in ["", "someone", "https://example.com/someone/lists", "someone/../x", "ftp://github.com/a/b", "some one/lists"] {
            assert!(Source::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reads_playlists_as_they_are_written_on_github() {
        let m3u = "\u{feff}#EXTM3U\n# Radio stations in Russia\n#EXTINF:-1 tvg-logo=\"https://a.example/logo.png\" group-title=\"rock;metal;hits;pop;dance\" radio=\"true\",Русский Рок, вечерний\n\
            http://rock.example.com/RusRock\n#EXTINF:0, - RP MELLOW\nhttp://stream.example.com/mellow\n#EXTGRP:Jazz\nhttps://jazz.example.com/live.aac\n\
            #EXTINF:-1 tvg-logo=\"http://192.168.1.1/x.png\",Praim Listen live\nhttps://listen.example.com/praim\n\
            #EXTINF:-1,Дома\nhttp://192.168.1.5:8000/live\n#EXTINF:-1,Повтор\nhttp://rock.example.com/RusRock\n#EXTINF:-1,Файл\nfile:///etc/passwd\n";
        let got = parse_list("x/ru.m3u", m3u.as_bytes());
        let brief: Vec<_> = got.iter().map(|s| (s.name.as_str(), s.icon.as_str(), s.genre.as_str())).collect();
        assert_eq!(brief, [
            ("Русский Рок, вечерний", "https://a.example/logo.png", "rock, metal, hits, pop"),
            ("RP MELLOW", "", ""),
            ("jazz.example.com", "", "Jazz"),
            ("Praim", "", "Jazz"),
        ]);
        assert!(got.iter().all(|s| s.id.starts_with("gh-")));
        let pls = "[playlist]\nNumberOfEntries=2\nFile1=https://a.example/one\nTitle1=One\nfile2=https://a.example/two\n";
        assert_eq!(parse_list("a.PLS", pls.as_bytes()).iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["One", "https://a.example/two"]);
        // Так станции выгружает сам плагин.
        let json = r#"[{"id":"st-own","name":"Кухня","url":"https://a.example/k","genre":"Рок","aliases":"кухонное, моё"},{"name":"","url":"https://a.example/x"}]"#;
        let got = parse_list("radio.json", json.as_bytes());
        assert_eq!((got.len(), got[0].name.as_str(), got[0].aliases.len()), (1, "Кухня", 2));
        assert!(got[0].id.starts_with("gh-"), "чужой id не подменит станцию из настроек");
    }

    #[test]
    fn home_devices_are_out_of_reach() {
        for url in ["http://127.0.0.1/a", "http://10.0.0.1/a", "http://localhost/a", "http://router/a", "http://nas.local/a", "http://[::1]/a", "http://[fd00::1]/a", "http://[fe80::1]/a", "http://100.64.0.1/a", "http://169.254.1.1/a"] {
            assert!(!public_url(url), "{url}");
        }
        assert!(public_url("http://8.8.8.8:8000/a") && public_url("https://radio.example.com/a"));
    }

    #[test]
    fn manifest_lists_and_plain_repositories() {
        let src = source("someone/radio");
        let names = |c: Catalog| c.lists.into_iter().map(|l| (l.name, l.file)).collect::<Vec<_>>();
        let full = r#"{"name":"Мои находки","stations":[{"name":"A","url":"https://a.example/a"}],"lists":[{"name":"Метал","file":"metal.json"},"rock/hard_rock.m3u",{"file":"../../etc"},{"file":"a.exe"}]}"#;
        let catalog = from_manifest(&src, full.as_bytes()).unwrap();
        assert_eq!(catalog.name, "Мои находки");
        assert_eq!(names(catalog), [("Мои находки".into(), "radio.json".into()), ("Метал".into(), "metal.json".into()), ("Hard rock".into(), "rock/hard_rock.m3u".to_string())]);
        assert_eq!(names(from_manifest(&source("someone/radio/sub"), br#"[{"name":"A","url":"https://a.example/a"}]"#).unwrap()), [("radio".into(), "sub/radio.json".to_string())]);
        assert!(from_manifest(&src, b"{}").is_err() && from_manifest(&src, b"oops").is_err());
        let tree = br#"{"tree":[{"path":"countries","type":"tree"},{"path":"countries/ru.m3u","type":"blob","size":9},{"path":"countries/ru.pls","type":"blob","size":9},
            {"path":"genres/lo-fi.m3u","type":"blob","size":9},{"path":"all.m3u","type":"blob","size":99000000},{"path":"README.md","type":"blob","size":9}]}"#;
        assert_eq!(names(from_tree(&src, tree).unwrap()), [("Россия".into(), "countries/ru.m3u".into()), ("Lo fi".into(), "genres/lo-fi.m3u".to_string())]);
        assert!(from_tree(&src, br#"{"tree":[]}"#).is_err());
    }

    #[test]
    fn spoken_names_find_stations() {
        let all = parse_list("a.m3u", "#EXTINF:-1,Наше Радио\nhttps://a.example/1\n#EXTINF:-1,Радио Ультра\nhttps://a.example/2\n#EXTINF:-1,Metal Hammer FM\nhttps://a.example/3\n".as_bytes());
        let best = |q: &str| all.iter().map(|s| (fit(s, &norm(q)), s.name.as_str())).max_by_key(|f| f.0).filter(|f| f.0 > 0).map(|f| f.1);
        assert_eq!((best("наше радио"), best("ультра"), best("радио ультра"), best("metal hammer"), best("metal")), (Some("Наше Радио"), Some("Радио Ультра"), Some("Радио Ультра"), Some("Metal Hammer FM"), Some("Metal Hammer FM")));
        assert_eq!((best("джаз"), best("радио"), best("")), (None, None, None));
    }

    /// Поддельный GitHub: каталог с `radio.json`, обычный репозиторий и поиск по теме.
    #[tokio::test]
    async fn loads_from_github_and_survives_without_it() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { break };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = match req.split_whitespace().nth(1).unwrap_or("") {
                    "/me/radio/HEAD/radio.json" => r#"{"name":"Мои","lists":[{"name":"Метал","file":"metal.m3u"}]}"#,
                    "/me/radio/HEAD/metal.m3u" => "#EXTINF:-1,Heavy\nhttps://h.example/heavy\n",
                    "/repos/them/lists/git/trees/HEAD?recursive=1" => r#"{"tree":[{"path":"jazz.m3u","type":"blob","size":9}]}"#,
                    path if path.starts_with("/search/repositories") => r#"{"items":[{"full_name":"me/radio"},{"full_name":"them/lists"}]}"#,
                    _ => "",
                };
                let status = if body.is_empty() { "404 Not Found" } else { "200 OK" };
                let _ = sock.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
            }
        });
        let dir = std::env::temp_dir().join(format!("radio-catalog-{}", std::process::id()));
        let hub = Hub::at(&dir, &base, &base);
        let mine = hub.open(&source("me/radio"), false).await.unwrap();
        assert_eq!((mine.name.as_str(), mine.lists[0].name.as_str()), ("Мои", "Метал"));
        assert_eq!(hub.stations(&mine.lists[0], false).await.unwrap()[0].name, "Heavy");
        assert_eq!(hub.open(&source("them/lists"), false).await.unwrap().lists[0].name, "Jazz");
        assert!(hub.open(&source("no/body"), false).await.is_err());
        // Без `radio.json` репозиторий сам в списке сообщества не появляется.
        assert_eq!(hub.community(&[], false).await.iter().map(|c| (c.name.as_str(), c.community)).collect::<Vec<_>>(), [("Мои", true)]);
        assert!(hub.community(&[source("ME/Radio")], false).await.is_empty(), "уже подключён");
        assert_eq!(hub.many(mine.lists.clone()).await.len(), 1);
        // GitHub недоступен: хватает сохранённого, нового нет.
        let offline = Hub::at(&dir, &base, &base);
        let offline = Hub { client: reqwest::Client::builder().proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap()).build().unwrap(), ..offline };
        assert_eq!(offline.open(&source("me/radio"), true).await.unwrap().name, "Мои");
        assert!(offline.open(&source("new/one"), false).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
