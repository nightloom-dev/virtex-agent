//! Одно TCP-соединение с Redis и маленький RESP (ADR-0012). Переподключения здесь нет. Настройки сокета — ADR-0018.

use std::io;
use std::os::fd::AsRawFd;
use std::time::Duration;

use lazarus_bench::summary::Group;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

/// Из `linux/tcp.h`, есть с ядра 6.15; в `libc` константы нет.
const TCP_RTO_MAX_MS: libc::c_int = 44;

#[derive(Debug, PartialEq)]
pub enum Reply {
    Status,
    Error(String),
    Bulk(Option<Vec<u8>>),
    Array(Vec<Reply>),
}

pub struct Conn {
    stream: BufReader<TcpStream>,
    /// Почему ядро не приняло предел паузы у группы `capped`.
    pub capped_refused: Option<String>,
}

impl Conn {
    pub async fn open(to: &str, group: Group) -> io::Result<Self> {
        let (stream, capped_refused) = socket(to, group).await?;
        Ok(Self { stream: BufReader::new(stream), capped_refused })
    }

    /// Одна команда и её ответ. После ошибки соединение не годится.
    pub async fn call(&mut self, command: &[&[u8]]) -> io::Result<Reply> {
        let mut out = format!("*{}\r\n", command.len()).into_bytes();
        for arg in command {
            out.extend(format!("${}\r\n", arg.len()).into_bytes());
            out.extend_from_slice(arg);
            out.extend_from_slice(b"\r\n");
        }
        self.stream.write_all(&out).await?;
        let (kind, rest) = self.line().await?;
        if kind != b'*' {
            return self.value(kind, rest).await;
        }
        // Массив в ответах на наши команды один и плоский (MGET).
        let mut items = Vec::new();
        for _ in 0..number(&rest)? {
            let (kind, rest) = self.line().await?;
            items.push(self.value(kind, rest).await?);
        }
        Ok(Reply::Array(items))
    }

    /// Между командами сервер молчит: возвращается, только когда соединение уже не годится, и говорит почему.
    pub async fn broken(&mut self) -> String {
        match self.stream.fill_buf().await {
            Ok([]) => "the server closed the connection".into(),
            Ok(_) => "a reply without a command".into(),
            Err(e) => e.to_string(),
        }
    }

    async fn line(&mut self) -> io::Result<(u8, String)> {
        let mut line = Vec::new();
        self.stream.read_until(b'\n', &mut line).await?;
        match line.strip_suffix(b"\r\n") {
            Some([kind, rest @ ..]) => Ok((*kind, String::from_utf8_lossy(rest).into_owned())),
            _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server closed the connection")),
        }
    }

    async fn value(&mut self, kind: u8, rest: String) -> io::Result<Reply> {
        match kind {
            b'+' => Ok(Reply::Status),
            b'-' => Ok(Reply::Error(rest)),
            b'$' if rest == "-1" => Ok(Reply::Bulk(None)),
            b'$' => {
                let mut data = vec![0; number(&rest)? + 2];
                self.stream.read_exact(&mut data).await?;
                data.truncate(data.len() - 2);
                Ok(Reply::Bulk(Some(data)))
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unreadable RESP reply")),
        }
    }
}

fn number(text: &str) -> io::Result<usize> {
    text.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "unreadable RESP length"))
}

/// Сокет нагрузки с настройками группы; второе — почему ядро не приняло предел паузы у `capped`.
pub async fn socket(to: &str, group: Group) -> io::Result<(TcpStream, Option<String>)> {
    let stream = TcpStream::connect(to).await?;
    stream.set_nodelay(true)?;
    let capped_refused = tune(&stream, group)?;
    Ok((stream, capped_refused))
}

fn tune(stream: &TcpStream, group: Group) -> io::Result<Option<String>> {
    if group == Group::NoKeepalive {
        return Ok(None);
    }
    let second = Duration::from_secs(1);
    let sock = SockRef::from(stream);
    // 127 повторов — предел ядра.
    sock.set_tcp_keepalive(&TcpKeepalive::new().with_time(second).with_interval(second).with_retries(127))?;
    if group == Group::Plain {
        return Ok(None);
    }
    let max_ms: libc::c_int = 1000;
    // SAFETY: дескриптор жив, пока жив `stream`; указатель и длина — от одной локальной переменной.
    let rc = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_RTO_MAX_MS,
            (&raw const max_ms).cast(),
            size_of_val(&max_ms) as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Ok(Some(io::Error::last_os_error().to_string()));
    }
    // Без него 15 повторов по секунде рвут соединение посреди failover.
    sock.set_tcp_user_timeout(Some(Duration::from_secs(120)))?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rto_max(stream: &TcpStream) -> libc::c_int {
        let (mut value, mut len): (libc::c_int, libc::socklen_t) = (0, size_of::<libc::c_int>() as libc::socklen_t);
        // SAFETY: дескриптор жив, буфер и длина — локальные переменные нужного размера.
        let rc = unsafe {
            let buf = (&raw mut value).cast();
            libc::getsockopt(stream.as_raw_fd(), libc::IPPROTO_TCP, TCP_RTO_MAX_MS, buf, &mut len)
        };
        assert_eq!(rc, 0, "тесту нужно ядро 6.15+: {}", io::Error::last_os_error());
        value
    }

    #[tokio::test]
    async fn each_group_gets_its_socket_options() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = listener.local_addr().unwrap().to_string();
        for group in [Group::Plain, Group::Capped, Group::NoKeepalive] {
            let conn = Conn::open(&to, group).await.unwrap();
            let stream = conn.stream.get_ref();
            let sock = SockRef::from(stream);
            assert_eq!(sock.keepalive().unwrap(), group != Group::NoKeepalive, "{group:?}");
            if group != Group::NoKeepalive {
                assert_eq!(sock.tcp_keepalive_time().unwrap(), Duration::from_secs(1));
                assert_eq!(sock.tcp_keepalive_interval().unwrap(), Duration::from_secs(1));
                assert_eq!(sock.tcp_keepalive_retries().unwrap(), 127);
            }
            let capped = group == Group::Capped;
            assert_eq!(rto_max(stream) == 1000, capped, "{group:?}");
            assert_eq!(sock.tcp_user_timeout().unwrap(), capped.then(|| Duration::from_secs(120)), "{group:?}");
        }
    }
}
