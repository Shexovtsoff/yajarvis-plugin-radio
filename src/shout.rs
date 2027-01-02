//! Старые серверы Shoutcast отвечают `ICY 200 OK` вместо `HTTP/1.0 200 OK`. Обычный HTTP-клиент
//! такой ответ не понимает, поэтому запрос к ним отправляем сами.
use std::{io, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use url::Url;

const HEAD_LIMIT: usize = 16 << 10;
const WAIT: Duration = Duration::from_secs(10);

pub struct Reply {
    headers: Vec<(String, Vec<u8>)>,
    /// Звук, который пришёл вместе с заголовками.
    rest: Vec<u8>,
    socket: TcpStream,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_slice())
    }

    /// Следующий кусок звука, `None` — сервер закрыл поток.
    pub async fn chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        if !self.rest.is_empty() {
            return Ok(Some(std::mem::take(&mut self.rest)));
        }
        let mut buf = vec![0; 8 << 10];
        let n = self.socket.read(&mut buf).await?;
        buf.truncate(n);
        Ok((n > 0).then_some(buf))
    }
}

/// Разобрать заголовки. `Ok(None)` — это не ответ Shoutcast.
fn parse_head(head: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let mut lines = head.split(|&b| b == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    let status = String::from_utf8_lossy(lines.next()?).into_owned();
    let mut words = status.split_whitespace();
    if !words.next()?.eq_ignore_ascii_case("ICY") || words.next()? != "200" {
        return None;
    }
    Some(lines.filter_map(|line| {
        let at = line.iter().position(|&b| b == b':')?;
        Some((String::from_utf8_lossy(&line[..at]).trim().to_string(), line[at + 1..].trim_ascii().to_vec()))
    }).collect())
}

fn head_end(data: &[u8]) -> Option<(usize, usize)> {
    let crlf = data.windows(4).position(|w| w == b"\r\n\r\n").map(|at| (at, at + 4));
    let lf = data.windows(2).position(|w| w == b"\n\n").map(|at| (at, at + 2));
    [crlf, lf].into_iter().flatten().min()
}

pub async fn open(url: &str, referer: &str, agent: &str) -> Result<Reply, String> {
    let url = Url::parse(url).map_err(|_| "некорректный URL")?;
    let (Some(host), Some(port), "http") = (url.host_str(), url.port_or_known_default(), url.scheme()) else {
        return Err("старые серверы работают только по http://".into());
    };
    let path = url.query().map_or_else(|| url.path().to_string(), |query| format!("{}?{query}", url.path()));
    let referer = referer.trim();
    let referer = if referer.is_empty() || referer.contains(['\r', '\n']) { String::new() } else { format!("Referer: {referer}\r\n") };
    let request = format!("GET {path} HTTP/1.0\r\nHost: {host}:{port}\r\nUser-Agent: {agent}\r\nAccept: */*\r\n{referer}Icy-MetaData: 1\r\nConnection: close\r\n\r\n");

    let connect = TcpStream::connect((host.trim_matches(['[', ']']), port));
    let mut socket = timeout(WAIT, connect).await.map_err(|_| "сервер не отвечает")?.map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    let head = async {
        socket.write_all(request.as_bytes()).await?;
        loop {
            if let Some(found) = head_end(&data) {
                return Ok(found);
            }
            if data.len() > HEAD_LIMIT || socket.read_buf(&mut data).await? == 0 {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
        }
    };
    let (end, body) = timeout(WAIT, head).await.map_err(|_| "сервер не отвечает")?.map_err(|_| "непонятный ответ сервера")?;
    let headers = parse_head(&data[..end]).ok_or("непонятный ответ сервера")?;
    Ok(Reply { headers, rest: data.split_off(body), socket })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answer(reply: &'static [u8]) -> (Result<Reply, String>, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/;stream.mp3?a=1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            // Заголовки приходят не одним куском.
            let (first, second) = reply.split_at(reply.len().min(9));
            sock.write_all(first).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            sock.write_all(second).await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let opened = open(&url, "https://example.com/", "Test/1").await;
        (opened, server.await.unwrap())
    }

    #[tokio::test]
    async fn understands_icy_200() {
        let (opened, request) = answer(b"ICY 200 OK\r\nicy-name:Radio X: metal\r\nicy-metaint: 8192\r\ncontent-type:audio/mpeg\r\n\r\n\xFF\xFBsound").await;
        assert!(request.starts_with("GET /;stream.mp3?a=1 HTTP/1.0\r\n") && request.contains("\r\nIcy-MetaData: 1\r\n") && request.contains("\r\nReferer: https://example.com/\r\n"), "{request}");
        let mut reply = opened.unwrap();
        assert_eq!((reply.header("Icy-Name"), reply.header("icy-metaint"), reply.header("Content-Type")), (Some(&b"Radio X: metal"[..]), Some(&b"8192"[..]), Some(&b"audio/mpeg"[..])));
        let mut sound = Vec::new();
        while let Some(part) = reply.chunk().await.unwrap() {
            sound.extend(part);
        }
        assert_eq!(sound, b"\xFF\xFBsound");
    }

    #[tokio::test]
    async fn refuses_everything_else() {
        for reply in [&b"ICY 401 Service Unavailable\r\n\r\n"[..], b"HTTP/1.0 200 OK\r\n\r\nx", b"SSH-2.0-OpenSSH\r\n"] {
            assert!(answer(reply).await.0.is_err());
        }
        assert!(open("https://example.com/", "", "Test/1").await.is_err());
    }
}
