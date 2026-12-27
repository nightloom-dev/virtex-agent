//! На настоящем ядре машины разработки (не гостевом ядре virtax): каждый тест уводит свой поток в новый сетевой
//! namespace, ставит там правило на UDP через `lo` и смотрит, что дошло до получателя. Нужны права: root или
//! `unshare -Urn cargo test`; нужны программы `ip` и `iptables`.

use std::io::ErrorKind;
use std::net::UdpSocket;
use std::process::Command;
use std::time::Duration;

use super::Queue;

pub(crate) const NUM: u16 = 7;
const RCVBUF: u32 = 1 << 20;

pub(crate) struct Net {
    to: UdpSocket,
    from: UdpSocket,
}

fn run(program: &str, args: &str) {
    let lock = std::env::temp_dir().join(format!("lazarus-xtables-{}.lock", std::process::id()));
    let out = Command::new(program)
        .args(args.split(' '))
        .env("XTABLES_LOCKFILE", lock)
        .output()
        .unwrap_or_else(|e| panic!("тесту нужна программа {program}: {e}"));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args}: {err}");
}

impl Net {
    pub(crate) fn new() -> Self {
        // SAFETY: unshare без указателей, меняет namespace только этого потока и запущенных из него программ.
        let rc = unsafe { libc::unshare(libc::CLONE_NEWNET) };
        let why = std::io::Error::last_os_error();
        assert_eq!(rc, 0, "нет прав на сетевой namespace ({why}): запусти root или `unshare -Urn cargo test`");
        run("ip", "link set lo up");
        let to = UdpSocket::bind("127.0.0.1:9000").unwrap();
        // Ожидание настоящее: доставку делает ядро, фейковым часам тут нечего двигать.
        to.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let from = UdpSocket::bind("127.0.0.1:0").unwrap();
        run("iptables", "-t mangle -A POSTROUTING -p udp --dport 9000 -j NFQUEUE --queue-num 7");
        Self { to, from }
    }

    pub(crate) fn send(&self, tags: std::ops::Range<u16>) {
        for tag in tags {
            self.from.send_to(&tag.to_be_bytes(), "127.0.0.1:9000").unwrap();
        }
    }

    /// Метки всех пакетов, дошедших до получателя.
    fn delivered(&self) -> Vec<u16> {
        let mut tags = Vec::new();
        let mut tag = [0; 2];
        loop {
            match self.to.recv(&mut tag) {
                Ok(_) => tags.push(u16::from_be_bytes(tag)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return tags,
                // SIGCHLD от iptables соседнего теста: с SO_RCVTIMEO ядро вызов само не перезапускает.
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => panic!("получатель: {e}"),
            }
        }
    }
}

fn drain(queue: &mut Queue) -> Vec<u32> {
    let mut ids = Vec::new();
    while queue.recv(&mut ids).unwrap() {}
    ids
}

#[test]
fn packets_wait_for_the_verdict_and_batch_stops_at_the_id() {
    let net = Net::new();
    let mut queue = Queue::bind(NUM, 100, RCVBUF).unwrap();
    net.send(0..3);
    let ids = drain(&mut queue);
    assert_eq!(ids.len(), 3);
    assert!(net.delivered().is_empty());
    assert_eq!(queue.counters().unwrap().held, 3);

    queue.release(ids[1]).unwrap();
    assert_eq!(net.delivered(), [0, 1]);
    assert_eq!(queue.counters().unwrap().held, 1);
    queue.release(ids[2]).unwrap();
    assert_eq!(net.delivered(), [2]);

    // Выпускать нечего: ядро отвечает ENOENT, это не сбой очереди.
    queue.release(ids[2]).unwrap();
    assert!(drain(&mut queue).is_empty());
}

#[test]
fn closed_socket_drops_held_and_new_packets() {
    let net = Net::new();
    let mut queue = Queue::bind(NUM, 100, RCVBUF).unwrap();
    net.send(0..2);
    assert_eq!(drain(&mut queue).len(), 2);
    drop(queue);
    assert!(net.delivered().is_empty());

    // Правило стоит, слушателя нет: ядро отбрасывает, отправитель может получить EPERM.
    let sent = net.from.send_to(&[0, 9], "127.0.0.1:9000");
    assert!(sent.is_ok() || sent.is_err_and(|e| e.kind() == ErrorKind::PermissionDenied));
    assert!(net.delivered().is_empty());
}

#[test]
fn full_queue_drops_and_counts() {
    let net = Net::new();
    let mut queue = Queue::bind(NUM, 4, RCVBUF).unwrap();
    net.send(0..10);
    let counters = queue.counters().unwrap();
    assert_eq!((counters.held, counters.full, counters.overrun), (4, 6, 0));
    let ids = drain(&mut queue);
    assert_eq!(ids.len(), 4);
    queue.release(ids[3]).unwrap();
    assert_eq!(net.delivered(), [0, 1, 2, 3]);
}

#[test]
fn socket_overrun_loses_no_held_packet() {
    let net = Net::new();
    let mut queue = Queue::bind(NUM, 10_000, 4096).unwrap();
    net.send(0..500);
    let counters = queue.counters().unwrap();
    assert!(counters.overrun > 0, "буфер не переполнился: {counters:?}");
    assert_eq!(counters.held + counters.overrun, 500);

    let mut ids = drain(&mut queue);
    assert_eq!(ids.len(), counters.held as usize);
    // После ENOBUFS и опустошения буфера новые пакеты снова доходят до агента.
    net.send(500..501);
    ids.extend(drain(&mut queue));
    assert_eq!(ids.len(), counters.held as usize + 1);

    queue.release(ids[ids.len() - 1]).unwrap();
    let delivered = net.delivered();
    assert_eq!((delivered.len(), delivered.last()), (ids.len(), Some(&500)));
}

#[test]
fn busy_queue_is_an_error() {
    let _net = Net::new();
    let _first = Queue::bind(NUM, 100, RCVBUF).unwrap();
    assert!(Queue::bind(NUM, 100, RCVBUF).is_err());
}

#[test]
fn kernel_refusal_comes_out_of_recv() {
    let _net = Net::new();
    let mut queue = Queue::bind(NUM, 100, RCVBUF).unwrap();
    // Verdict чужой, не занятой очереди ядро отклоняет сообщением об ошибке.
    queue.num = NUM + 1;
    queue.release(1).unwrap();
    assert!(queue.recv(&mut Vec::new()).is_err());
}
