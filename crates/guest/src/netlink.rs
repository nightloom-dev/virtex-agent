//! Очередь `NFQUEUE` через netlink на `libc` (ADR-0004, ADR-0012). Формат — `linux/netfilter/nfnetlink_queue.h`.
//!
//! Агент получает только `packet_id` (`NFQNL_COPY_META`), пакеты лежат в ядре до пакетного verdict. Флаги очереди не
//! ставятся вовсе, значит и `NFQA_CFG_F_FAIL_OPEN`: закрытый сокет (и смерть агента) отбрасывает удержанное и новое.
//!
//! `ENOBUFS`: сокет не успел за ядром. Пакет, сообщение о котором не влезло, ядро отбросило само и в очередь не
//! поставило, поэтому учёт не расходится: всё, что лежит в очереди, дойдёт до `recv`. Ошибку пропускаем и читаем дальше —
//! новые сообщения ядро начнёт слать, когда буфер опустеет. Потери видны в [`Counters::overrun`].

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use tokio::io::Interest;
use tokio::io::unix::{AsyncFd, AsyncFdReadyGuard};

const SUBSYS_QUEUE: u16 = 3;
const MSG_PACKET: u16 = SUBSYS_QUEUE << 8;
const MSG_CONFIG: u16 = SUBSYS_QUEUE << 8 | 2;
const MSG_VERDICT_BATCH: u16 = SUBSYS_QUEUE << 8 | 3;
const NFQA_PACKET_HDR: u16 = 1;
const NFQA_VERDICT_HDR: u16 = 2;
const NFQA_CFG_CMD: u16 = 1;
const NFQA_CFG_PARAMS: u16 = 2;
const NFQA_CFG_QUEUE_MAXLEN: u16 = 3;
const CMD_BIND: u8 = 1;
const COPY_META: u8 = 1;
const NF_ACCEPT: u32 = 1;
/// `nlmsghdr` и за ним `nfgenmsg`.
const NLMSG_HDR: usize = 16;
const NFGEN: usize = 4;
/// Сколько сообщений читает один `recv`: под потоком пакетов вызывающий получает управление обратно.
const BATCH: usize = 1024;

/// Строка очереди из `/proc/net/netfilter/nfnetlink_queue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// Пакетов в очереди ядра.
    pub held: u32,
    /// Отброшено: очередь полна.
    pub full: u32,
    /// Отброшено: сообщение не влезло в буфер сокета.
    pub overrun: u32,
}

/// Привязка к очереди. Пока значение живо, очередь держит пакеты.
#[derive(Debug)]
pub struct Queue {
    fd: OwnedFd,
    num: u16,
    buf: Box<[u8; 8192]>,
}

/// Ожидание сообщений в цикле событий tokio. Держит свою копию дескриптора, поэтому [`Queue`] остаётся свободной для
/// чтения и verdict.
#[derive(Debug)]
pub struct Watch(AsyncFd<OwnedFd>);

impl Watch {
    /// В сокете могут быть сообщения. `clear_ready` — только после того, как [`Queue::recv`] вернул `false`.
    pub async fn readable(&self) -> io::Result<AsyncFdReadyGuard<'_, OwnedFd>> {
        self.0.readable().await
    }
}

impl Queue {
    /// Занимает очередь `num` на `maxlen` пакетов с буфером приёма `rcvbuf` байт. При первом старте правило ставится только
    /// после этого; после перезапуска агента оно может уже стоять, и пакеты идут прямо во время вызова.
    ///
    /// `maxlen` больше 65 536 не действует: ядро (6.18) держит номера в хеше с `max_size` 32768, лишнее уходит в `full`.
    pub fn bind(num: u16, maxlen: u32, rcvbuf: u32) -> io::Result<Self> {
        let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        // SAFETY: socket без указателей; дескриптор сразу получает единственного владельца.
        let fd = unsafe {
            let fd = libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_NETFILTER);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        let mut queue = Self { fd, num, buf: Box::new([0; 8192]) };
        queue.set_rcvbuf(rcvbuf)?;

        // Пока режим не задан (`COPY_NONE`), ядро отбрасывает пакеты и сообщений о них не шлёт, поэтому первым в сокете
        // будет подтверждение, даже если правило уже стоит.
        queue.send(
            MSG_CONFIG,
            libc::NLM_F_ACK,
            &[(NFQA_CFG_CMD, &[CMD_BIND, 0, 0, 0]), (NFQA_CFG_QUEUE_MAXLEN, &maxlen.to_be_bytes())],
        )?;
        // Ядро отвечает на config прямо внутри send.
        let len = queue.read()?;
        match parse_error(&queue.buf[..len]) {
            Some(0) => {}
            Some(errno) => return Err(io::Error::from_raw_os_error(errno)),
            None => return Err(broken("got another message instead of an acknowledgement")),
        }
        // Без `NLM_F_ACK`: с этого сообщения идут пакеты. Отказ ядра вернёт `recv`.
        let mut params = [0; 5]; // copy_range = 0, copy_mode
        params[4] = COPY_META;
        queue.send(MSG_CONFIG, 0, &[(NFQA_CFG_PARAMS, &params)])?;
        Ok(queue)
    }

    /// Звать внутри рантайма tokio.
    pub fn watch(&self) -> io::Result<Watch> {
        let fd = self.fd.try_clone()?;
        // SAFETY: `OwnedFd` держит один и тот же открытый дескриптор всё время жизни `AsyncFd`, который им владеет.
        let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        Ok(Watch(fd))
    }

    /// Дописывает в `ids` номера пришедших пакетов в порядке очереди. `true` — прочитана полная пачка и в сокете может
    /// оставаться ещё; `false` — сокет пуст. Любая ошибка означает, что очереди доверять нельзя.
    pub fn recv(&mut self, ids: &mut Vec<u32>) -> io::Result<bool> {
        for _ in 0..BATCH {
            let len = match self.read() {
                Ok(len) => len,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => continue,
                Err(e) => return Err(e),
            };
            parse(&self.buf[..len], ids)?;
        }
        Ok(true)
    }

    /// Пакетный verdict: выпускает всё по `upto` включительно; перенос номера через 2^32 ядро учитывает само
    /// (`nfq_id_after`). Отказ ядра приходит сообщением, его вернёт следующий `recv`.
    pub fn release(&self, upto: u32) -> io::Result<()> {
        let mut verdict = [0; 8];
        verdict[..4].copy_from_slice(&NF_ACCEPT.to_be_bytes());
        verdict[4..].copy_from_slice(&upto.to_be_bytes());
        self.send(MSG_VERDICT_BATCH, 0, &[(NFQA_VERDICT_HDR, &verdict)])
    }

    /// Счётчики своей очереди в сетевом namespace вызывающего потока.
    pub fn counters(&self) -> io::Result<Counters> {
        let table = std::fs::read_to_string("/proc/thread-self/net/netfilter/nfnetlink_queue")?;
        // queue_num peer_portid queue_total copy_mode copy_range queue_dropped user_dropped id_sequence 1
        let row = table.lines().find_map(|line| {
            let f: Vec<u32> = line.split_whitespace().map_while(|w| w.parse().ok()).collect();
            (f.len() >= 7 && f[0] == u32::from(self.num)).then(|| Counters { held: f[2], full: f[5], overrun: f[6] })
        });
        row.ok_or_else(|| broken("the queue is not in /proc/net/netfilter/nfnetlink_queue"))
    }

    /// `SO_RCVBUFFORCE` обходит `rmem_max`, но требует прав в начальном user namespace; без них — обычный `SO_RCVBUF`.
    fn set_rcvbuf(&self, bytes: u32) -> io::Result<()> {
        let bytes = libc::c_int::try_from(bytes).unwrap_or(libc::c_int::MAX);
        let set = |option| {
            // SAFETY: указатель на локальный c_int, длина — его размер.
            let rc = unsafe {
                libc::setsockopt(
                    self.fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    option,
                    (&raw const bytes).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        };
        set(libc::SO_RCVBUFFORCE).or_else(|_| set(libc::SO_RCVBUF))
    }

    /// Неподключённый netlink-сокет шлёт ядру.
    fn send(&self, kind: u16, flags: libc::c_int, attrs: &[(u16, &[u8])]) -> io::Result<()> {
        let msg = message(kind, libc::NLM_F_REQUEST | flags, self.num, attrs);
        // SAFETY: указатель и длина одного и того же живого буфера.
        let sent = unsafe { libc::send(self.fd.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) };
        if sent < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Одна датаграмма в `buf`, без ожидания.
    fn read(&mut self) -> io::Result<usize> {
        let flags = libc::MSG_DONTWAIT | libc::MSG_TRUNC;
        // SAFETY: ядро пишет не больше `buf.len()` байт в свой буфер.
        let got = unsafe { libc::recv(self.fd.as_raw_fd(), self.buf.as_mut_ptr().cast(), self.buf.len(), flags) };
        let len = usize::try_from(got).map_err(|_| io::Error::last_os_error())?;
        if len > self.buf.len() {
            return Err(broken("a kernel message did not fit into the buffer"));
        }
        Ok(len)
    }
}

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn message(kind: u16, flags: libc::c_int, queue: u16, attrs: &[(u16, &[u8])]) -> Vec<u8> {
    let mut msg = vec![0; NLMSG_HDR + NFGEN]; // seq, pid, family и version — нули
    msg[4..6].copy_from_slice(&kind.to_ne_bytes());
    msg[6..8].copy_from_slice(&(flags as u16).to_ne_bytes());
    msg[NLMSG_HDR + 2..].copy_from_slice(&queue.to_be_bytes());
    for (attr, data) in attrs {
        msg.extend_from_slice(&(4 + data.len() as u16).to_ne_bytes());
        msg.extend_from_slice(&attr.to_ne_bytes());
        msg.extend_from_slice(data);
        msg.resize(msg.len().next_multiple_of(4), 0);
    }
    let len = msg.len() as u32;
    msg[..4].copy_from_slice(&len.to_ne_bytes());
    msg
}

/// Код из `NLMSG_ERROR` (0 — подтверждение); `None` — это не он.
fn parse_error(msg: &[u8]) -> Option<i32> {
    let kind = u16::from_ne_bytes(msg.get(4..6)?.try_into().ok()?);
    let code = msg.get(NLMSG_HDR..NLMSG_HDR + 4)?.try_into().ok()?;
    (i32::from(kind) == libc::NLMSG_ERROR).then(|| -i32::from_ne_bytes(code))
}

/// Разбирает датаграмму. `ENOENT` от ядра — не сбой: verdict не нашёл в очереди ни одного пакета.
fn parse(mut data: &[u8], ids: &mut Vec<u32>) -> io::Result<()> {
    while !data.is_empty() {
        let head = data.get(..NLMSG_HDR).ok_or_else(|| broken("truncated header"))?;
        let len = u32::from_ne_bytes([head[0], head[1], head[2], head[3]]) as usize;
        let msg = data.get(..len).filter(|_| len >= NLMSG_HDR);
        let msg = msg.ok_or_else(|| broken("wrong message length"))?;
        match parse_error(msg) {
            Some(0 | libc::ENOENT) => {}
            Some(errno) => return Err(io::Error::from_raw_os_error(errno)),
            None if u16::from_ne_bytes([head[4], head[5]]) == MSG_PACKET => {
                ids.push(packet_id(msg).ok_or_else(|| broken("a packet without NFQA_PACKET_HDR"))?);
            }
            None => return Err(broken("unknown message")),
        }
        data = &data[len.next_multiple_of(4).min(data.len())..];
    }
    Ok(())
}

fn packet_id(msg: &[u8]) -> Option<u32> {
    let mut attrs = msg.get(NLMSG_HDR + NFGEN..)?;
    while let Some(head) = attrs.get(..4) {
        let len = usize::from(u16::from_ne_bytes([head[0], head[1]]));
        let attr = attrs.get(4..len)?;
        if u16::from_ne_bytes([head[2], head[3]]) & libc::NLA_TYPE_MASK as u16 == NFQA_PACKET_HDR {
            return Some(u32::from_be_bytes(attr.get(..4)?.try_into().ok()?));
        }
        attrs = attrs.get(len.next_multiple_of(4)..)?;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests;
