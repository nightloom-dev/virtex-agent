//! Нагрузка `ssh`: живые сессии системного `ssh` без переподключений. В оболочке переменная — регистр, в `vim` каждое
//! набранное слово — дописывание, а сохранённый файл в конце читается отдельной сессией.

use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use lazarus_bench::history::{Op, Outcome};
use lazarus_bench::summary::{Client, Group, Moment, UPTIME_BACK};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::run::{self, At, DRAIN, History, Signals, Waited};

/// Срок на открытие сессии. Под защитой каждый ответ сервера ждёт своей точки, и вход с `vim` — это десятки эпох.
const CONNECT: Duration = Duration::from_secs(60);

/// Событие фокуса xterm: `vim` просит такие сам, в файл по нему ничего не пишет, только дорисовывает экран.
const FOCUS: &[u8] = b"\x1b[I";

#[derive(clap::Args)]
pub struct Args {
    /// Address of sshd, HOST:PORT.
    #[arg(long)]
    to: String,
    #[arg(long)]
    user: String,
    /// Private key.
    #[arg(long)]
    key: PathBuf,
    /// History file, overwritten.
    #[arg(long)]
    history: PathBuf,
    /// Shell sessions without keepalive, besides the one shell and the one vim that have it.
    #[arg(long, default_value_t = 1)]
    no_keepalive: u32,
    /// Pause of a session between operations.
    #[arg(long, default_value_t = 1000)]
    pause_ms: u64,
    /// Without it the run lasts until SIGTERM or SIGINT.
    #[arg(long)]
    seconds: Option<u64>,
    /// How long after the run a silent keepalive session is awaited since its last answer, and then how long a new
    /// session tries to read the vim file.
    #[arg(long, default_value_t = CONNECT.as_secs())]
    verify_s: u64,
    /// Seconds of vim silence, on opening and on a step, after which it is sent a focus event, and again until it
    /// answers.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    nudge_s: u64,
}

/// Живой процесс `ssh`; убивается вместе со значением.
struct Link {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: ChildStderr,
    /// Вывод после последней посылки.
    seen: Vec<u8>,
    host: String,
    /// Толкать ли молчащую сессию событием фокуса: номер клиента и срок тишины.
    nudge: Option<(u32, Duration)>,
}

impl Link {
    fn open(args: &Args, keepalive: bool, tty: bool, remote: &str) -> io::Result<Self> {
        let (host, port) = args.to.rsplit_once(':').ok_or_else(|| io::Error::other("--to: expected HOST:PORT"))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let mut command = Command::new("ssh");
        // Чужой конфиг мог бы свести сессии в одно соединение (ControlMaster).
        command.args(["-F", "/dev/null", if tty { "-tt" } else { "-T" }, "-p", port, "-l", &args.user, "-i"]);
        command.arg(&args.key);
        // При трёх неотвеченных запросах по умолчанию ssh сдаётся за секунды (ADR-0018).
        // Считает не только `connect`, но и обмен ключами.
        let connect = format!("ConnectTimeout={}", CONNECT.as_secs());
        for option in [
            "IdentitiesOnly=yes",
            "BatchMode=yes",
            "StrictHostKeyChecking=no",
            "UserKnownHostsFile=/dev/null",
            &connect,
            "ServerAliveCountMax=120",
            if keepalive { "ServerAliveInterval=1" } else { "ServerAliveInterval=0" },
        ] {
            command.args(["-o", option]);
        }
        command.args(["--", host, remote]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // Своя группа: Ctrl-C в терминале останавливает нагрузку, а не рвёт сессии.
        let spawned = command.process_group(0).kill_on_drop(true).spawn();
        let mut child = spawned.map_err(|e| io::Error::new(e.kind(), format!("cannot start the ssh program: {e}")))?;
        let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        Ok(Self {
            child,
            stdin: stdin.expect("piped"),
            stdout: stdout.expect("piped"),
            stderr: stderr.expect("piped"),
            seen: Vec::new(),
            host: host.into(),
            nudge: None,
        })
    }

    /// Посылает `input` и читает вывод, пока `found` не найдёт в нём ответ. `Err` — сессия кончилась и почему.
    async fn exchange<T>(&mut self, input: &str, found: impl Fn(&[u8]) -> Option<T>) -> Result<T, String> {
        self.seen.clear();
        if self.stdin.write_all(input.as_bytes()).await.is_err() {
            return Err(self.broken().await);
        }
        let mut chunk = [0; 4096];
        let mut heard = Instant::now();
        let mut nudged = heard;
        loop {
            if let Some(answer) = found(&self.seen) {
                return Ok(answer);
            }
            let read = self.stdout.read(&mut chunk);
            let read = match self.nudge {
                Some((client, after)) => match timeout_at(nudged + after, read).await {
                    Ok(read) => read,
                    // vim 9.1 может уснуть в ожидании клавиши, не нарисовав принятое (docs/modules/bench-internals.md).
                    Err(_) => {
                        nudged = Instant::now();
                        let silent = (nudged - heard).as_secs();
                        eprintln!("client {client}: vim silent for {silent} s, focus event sent");
                        if self.stdin.write_all(FOCUS).await.is_err() {
                            return Err(self.broken().await);
                        }
                        continue;
                    }
                },
                None => read.await,
            };
            match read {
                Ok(n) if n > 0 => self.seen.extend_from_slice(&chunk[..n]),
                _ => return Err(self.broken().await),
            }
            heard = Instant::now();
            nudged = heard;
        }
    }

    /// Возвращается, только когда сессия кончилась, и говорит почему.
    async fn broken(&mut self) -> String {
        let mut chunk = [0; 4096];
        while self.stdout.read(&mut chunk).await.is_ok_and(|n| n > 0) {}
        let status = self.child.wait().await.map_or_else(|e| e.to_string(), |s| s.to_string());
        let mut said = Vec::new();
        let _ = timeout(Duration::from_secs(1), self.stderr.read_to_end(&mut said)).await;
        let said = String::from_utf8_lossy(&said);
        format!("ssh exited ({status}): {}", nameless(last_said(&said), &self.host))
    }
}

/// Последняя непустая строка; стартовое предупреждение о ключе узла причиной не бывает.
fn last_said(said: &str) -> &str {
    let tells = |l: &&str| !l.trim().is_empty() && !l.starts_with("Warning: Permanently added");
    said.lines().rev().find(tells).unwrap_or_default()
}

/// Строка ssh без адресов и имён: сводка и история идут в `results/` (ADR-0010).
fn nameless(line: &str, host: &str) -> String {
    let names = |piece: &str| {
        let piece = piece.trim_end_matches([':', '.']);
        piece.eq_ignore_ascii_case(host) || piece.parse::<IpAddr>().is_ok() || piece.parse::<SocketAddr>().is_ok()
    };
    let hidden = |word: &str| word.contains('@') || word.split(['[', ']', '(', ')', ',', '\'', '"']).any(names);
    line.split_whitespace().map(|w| if hidden(w) { "HOST" } else { w }).collect::<Vec<_>>().join(" ")
}

/// Что оболочка говорит о себе на каждом шаге.
#[derive(Debug, Clone, PartialEq)]
struct Tick {
    /// Значение регистра до этого шага.
    old: Option<String>,
    pid: u32,
    boot: String,
    uptime: f64,
}

/// Команда оболочке: прежнее значение, запись `value`, PID, boot_id и uptime — одной строкой ответа.
fn command(seq: u64, value: Option<u64>) -> String {
    let write = value.map_or_else(String::new, |v| format!("v={v}; "));
    format!(
        "o=$v; {write}read -r b </proc/sys/kernel/random/boot_id; read -r u x </proc/uptime; \
         echo \"@ {seq} ${{o:--}} $$ $b $u\"\n"
    )
}

/// Ответ на команду `seq` в выводе: `None` — ещё не пришёл.
fn answer(seen: &[u8], seq: u64) -> Option<Result<Tick, String>> {
    let text = String::from_utf8_lossy(seen);
    let line = text.split_inclusive('\n').find(|l| l.starts_with("@ ") && l.ends_with('\n'))?;
    let tick = match line.split_whitespace().collect::<Vec<_>>()[..] {
        ["@", n, old, pid, boot, uptime] if n.parse() == Ok(seq) => pid
            .parse()
            .ok()
            .zip(uptime.parse().ok())
            .map(|(pid, uptime)| Tick { old: (old != "-").then(|| old.into()), pid, boot: boot.into(), uptime }),
        _ => None,
    };
    Some(tick.ok_or_else(|| format!("unexpected answer {line:?}")))
}

/// Первый и последний ответ одной оболочки и не менялось ли между ними то, что меняться не должно.
struct Life {
    boot: String,
    last: Tick,
    same: bool,
}

/// Учитывает ответ. `Some` — что в нём сменилось из того, что меняться не должно.
fn follow(life: &mut Option<Life>, tick: Tick) -> Option<&'static str> {
    let Some(l) = life else {
        *life = Some(Life { boot: tick.boot.clone(), last: tick, same: true });
        return None;
    };
    // Откат uptime — последним: его одного объясняет откат к базовой точке.
    let changed = if tick.pid != l.last.pid {
        Some("another PID")
    } else if tick.boot != l.boot {
        Some("another boot_id")
    } else {
        (tick.uptime < l.last.uptime).then_some(UPTIME_BACK)
    };
    l.same &= changed.is_none();
    l.last = tick;
    changed
}

/// Все оболочки остались собой и видят одну загрузку.
fn same(lives: &[Life]) -> Option<bool> {
    let boot = &lives.first()?.boot;
    Some(lives.iter().all(|l| l.same && l.boot == *boot))
}

/// Вывод терминала без ESC-последовательностей.
fn visible(raw: &[u8]) -> String {
    let mut bytes = raw.iter().copied();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        if b != 0x1b {
            out.push(b);
            continue;
        }
        match bytes.next() {
            Some(b'[') => _ = bytes.find(|c| (0x40..=0x7e).contains(c)),
            Some(b']') => _ = bytes.find(|c| *c == 0x07 || *c == b'\\'),
            Some(b'(' | b')') => _ = bytes.next(),
            _ => {}
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Что набрать в `vim` на шаге `n`. Перевод строки — перед словом: после него экран прокрутился бы посреди слова, и `vim`,
/// прочитав ввод двумя кусками, нарисовал бы его в двух местах — в выводе такого слова нет.
fn typed(n: u64) -> String {
    format!("{}w{n}.", if n > 1 { "\r" } else { "" })
}

fn shows(text: &'static str) -> impl Fn(&[u8]) -> Option<()> {
    move |seen| visible(seen).contains(text).then_some(())
}

struct Session {
    me: Client,
    link: Link,
    /// Ключ регистра оболочки или списка vim.
    key: String,
    vim: bool,
    life: Option<Life>,
    /// Последнее чтение оболочки удалось; у vim — файл сохранён.
    checked: bool,
}

/// Открытие сессии не дольше `CONNECT`.
async fn in_time<T>(open: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    let late = |_| Err(format!("the session did not open in {} s", CONNECT.as_secs()));
    timeout(CONNECT, open).await.unwrap_or_else(late)
}

struct Load {
    args: Args,
    history: History,
}

impl Load {
    /// Файл vim на той стороне.
    fn file(&self) -> String {
        format!("/tmp/lazarus-bench-{:x}.txt", self.history.start_us)
    }

    /// Срок `--verify-s`.
    fn verify(&self) -> Duration {
        Duration::from_secs(self.args.verify_s)
    }

    /// Открывает сессию и ждёт, пока она заговорит.
    async fn open(&self, client: u32, keepalive: bool, vim: bool) -> Result<(Link, Option<Life>), String> {
        // Сообщения vim — по-английски: по ним видно, что он перешёл в режим вставки.
        let remote = if vim {
            format!("LC_ALL=C TERM=xterm exec vim -N -u NONE -i NONE -n {}", self.file())
        } else {
            "exec sh".into()
        };
        let mut link = Link::open(&self.args, keepalive, vim, &remote).map_err(|e| e.to_string())?;
        let mut life = None;
        if vim {
            link.nudge = Some((client, Duration::from_secs(self.args.nudge_s)));
            // Набирать раньше нельзя: пока vim не взял терминал, ввод отражает сам терминал.
            let mut entered = link.exchange("", shows("~")).await;
            if entered.is_ok() {
                entered = link.exchange("i", shows("INSERT")).await;
            }
            // С терминалом ошибка той стороны приходит не в stderr, а на экран; до терминала могло и не дойти.
            if let Err(why) = entered {
                let screen = nameless(last_said(&visible(&link.seen)), &link.host);
                return Err(if screen.is_empty() { why } else { format!("{why}; on screen: {screen}") });
            }
        } else {
            // Первому ответу меняться ещё не от чего.
            follow(&mut life, link.exchange(&command(0, None), |s| answer(s, 0)).await??);
        }
        Ok((link, life))
    }

    /// Ответ оболочки: первую перемену запоминает сводка.
    fn heard(&self, me: &mut Client, life: &mut Option<Life>, tick: Tick) {
        if let Some(why) = follow(life, tick) {
            me.changed.get_or_insert_with(|| Moment { at_us: self.history.now(), why: why.into() });
        }
    }

    /// Один шаг сессии и его запись в историю. `Err` внутри — почему сессия оборвана.
    async fn step(&self, session: &mut Session, n: u64, stop: &watch::Receiver<bool>) -> io::Result<Step> {
        let (me, key, vim, link) = (&mut session.me, &session.key, session.vim, &mut session.link);
        let step = async {
            if vim {
                let word = format!("w{n}.");
                let echoed = |s: &[u8]| visible(s).contains(&word).then_some(None);
                link.exchange(&typed(n), echoed).await
            } else {
                link.exchange(&command(n, Some(n)), |s| answer(s, n)).await?.map(Some)
            }
        };
        let Waited { reply, at: At { call_us: call, took_us: waited } } =
            run::wait_reply(&self.history, me, stop, self.verify(), step).await;
        let outcome = if matches!(reply, Some(Ok(_))) { Outcome::Ok } else { Outcome::Unknown };
        if session.vim {
            self.history.write(me.client, 1, Op::Append(format!("w{n}.")), key, call, outcome)?;
        } else {
            // Чтение и запись — одной командой: прежнее значение видно до того, как его перезаписали.
            let old = reply.as_ref().and_then(|r| r.as_ref().ok()).and_then(|t| t.as_ref()?.old.clone());
            self.history.write(me.client, 1, Op::Read(old), key, call, outcome)?;
            self.history.write(me.client, 1, Op::Write(n.to_string()), key, call, outcome)?;
        }
        Ok(match reply {
            Some(Ok(tick)) => {
                me.acked += 1;
                me.latencies.push(waited);
                if let Some(tick) = tick {
                    self.heard(me, &mut session.life, tick);
                }
                Step::Done
            }
            Some(Err(why)) => Step::Broken(why),
            None => Step::Silent,
        })
    }

    /// Шагает, пока прогон идёт и сессия цела, потом сверяет или сохраняет. `Err` — не записалась история.
    async fn client(&self, mut session: Session, stop: watch::Receiver<bool>) -> io::Result<Session> {
        let mut n = 0;
        while !*stop.borrow() {
            n += 1;
            let broken = match self.step(&mut session, n, &stop).await? {
                Step::Silent => return Ok(session),
                Step::Broken(why) => Some(why),
                Step::Done => run::pause(session.link.broken(), &stop, self.args.pause_ms).await,
            };
            if let Some(why) = broken {
                self.history.close(&mut session.me, why)?;
                return Ok(session);
            }
        }
        // Обрыв, замеченный только здесь, — тоже обрыв. Молчание до конца срока им не считается. Под защитой ответ после
        // отказа ждёт повтора TCP или конца окна, поэтому сессию с keepalive ждём до `--verify-s`.
        let drain = if session.me.group == Group::NoKeepalive { DRAIN } else { self.verify() };
        if session.vim {
            // После `:wq` толкать нечего.
            session.link.nudge = None;
            let quit = async {
                let Err(why) = session.link.exchange("\x1b:wq\r", |_| None::<Infallible>).await;
                // Сессия кончилась в любом случае; сохранён файл, только если vim и `ssh` вышли с нулём.
                if session.link.child.wait().await.is_ok_and(|s| s.success()) { Ok(()) } else { Err(why) }
            };
            match timeout(drain, quit).await {
                Ok(Ok(())) => session.checked = true,
                Ok(Err(why)) => self.history.close(&mut session.me, why)?,
                Err(_) => {}
            }
        } else {
            let call = self.history.now();
            let last = command(n + 1, None);
            match timeout(drain, session.link.exchange(&last, |s| answer(s, n + 1))).await {
                Ok(Ok(Ok(tick))) => {
                    let read = Op::Read(tick.old.clone());
                    self.history.write(session.me.client, 1, read, &session.key, call, Outcome::Ok)?;
                    self.heard(&mut session.me, &mut session.life, tick);
                    session.checked = true;
                }
                Ok(Ok(Err(why)) | Err(why)) => self.history.close(&mut session.me, why)?,
                Err(_) => {}
            }
        }
        Ok(session)
    }

    /// Читает сохранённый файл vim новой сессией. `false` — прочитать не вышло.
    async fn read_back(&self, reader: u32, key: &str) -> io::Result<bool> {
        let file = self.file();
        let remote = format!("cat {file} && echo @end && rm {file}");
        let deadline = Instant::now() + self.verify();
        let mut number = 0;
        while Instant::now() < deadline {
            number += 1;
            let call = self.history.now();
            let mut link = Link::open(&self.args, true, false, &remote)?;
            let whole = |s: &[u8]| String::from_utf8_lossy(s).strip_suffix("@end\n").map(str::to_owned);
            if let Ok(Ok(text)) = timeout_at(deadline, link.exchange("", whole)).await {
                let words = text.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
                self.history.write(reader, number, Op::List(words), key, call, Outcome::Ok)?;
                return Ok(true);
            }
            sleep(Duration::from_millis(100)).await;
        }
        Ok(false)
    }
}

enum Step {
    Done,
    Broken(String),
    /// Ответа не дождались до конца прогона: сессия не оборвана.
    Silent,
}

pub async fn run(args: Args) -> Result<()> {
    let mut signals = Signals::new()?;
    let history = History::create(&args.history)?;
    let load = Arc::new(Load { args, history });
    let count = 2 + load.args.no_keepalive;
    let mut connected = Vec::new();
    let mut failed = Vec::new();
    let mut interrupted = false;
    for client in 1..=count {
        let (group, vim) = (if client > 2 { Group::NoKeepalive } else { Group::Plain }, client == 2);
        let key = format!("b{:x}:{client}:{}", load.history.start_us, if vim { "vim" } else { "v" });
        let mut me = run::client(client, group);
        // Брошенное открытие уносит с собой и свой `ssh`.
        let open = in_time(load.open(client, group != Group::NoKeepalive, vim));
        let Some(opened) = signals.unless(open).await else {
            interrupted = true;
            break;
        };
        match opened {
            Ok((link, life)) => {
                me.opened_us = life.is_some().then(|| load.history.now());
                connected.push(Session { me, link, key, vim, life, checked: false });
            }
            Err(why) => {
                load.history.close(&mut me, why)?;
                failed.push(me);
            }
        }
    }
    if !interrupted {
        run::ensure_connected(connected.len(), &failed)?;
    }
    let (stop, stopping) = watch::channel(interrupted);
    let mut tasks = JoinSet::new();
    for session in connected {
        let (load, stopping) = (load.clone(), stopping.clone());
        tasks.spawn(async move { load.client(session, stopping).await });
    }
    let (done, seconds) = run::drive(tasks, stop, load.args.seconds, signals).await?;

    let (mut clients, mut lives, mut unread) = (failed, Vec::new(), 0);
    for session in done {
        let read = if session.vim {
            session.checked && load.read_back(count + 1, &session.key).await.context("final check")?
        } else {
            session.checked
        };
        // Оборванная видна в `closed` и `unverified`, без keepalive обещаний нет.
        unread += usize::from(!read && session.me.closed.is_none() && session.me.group != Group::NoKeepalive);
        lives.extend(session.life);
        clients.push(session.me);
    }
    let mut summary = run::summary(clients, seconds);
    summary.unread = unread;
    summary.same = same(&lives);
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(pid: u32, boot: &str, uptime: f64) -> Tick {
        Tick { old: None, pid, boot: boot.into(), uptime }
    }

    fn life(ticks: &[Tick]) -> Life {
        let mut life = None;
        for t in ticks {
            follow(&mut life, t.clone());
        }
        life.unwrap()
    }

    #[test]
    fn same_means_one_shell_one_boot_and_uptime_that_never_goes_back() {
        let start = tick(7, "a", 10.0);
        let kept = |next| same(&[life(&[start.clone(), next])]);
        assert_eq!(kept(tick(7, "a", 10.0)), Some(true));
        assert_eq!(kept(tick(7, "a", 9.9)), Some(false));
        assert_eq!(kept(tick(8, "a", 11.0)), Some(false));
        assert_eq!(kept(tick(7, "b", 11.0)), Some(false));
        // Откат один раз — не та же, даже если потом всё снова растёт.
        assert_eq!(same(&[life(&[start.clone(), tick(7, "a", 9.0), tick(7, "a", 12.0)])]), Some(false));
        assert_eq!(same(&[life(std::slice::from_ref(&start)), life(&[tick(9, "b", 10.0)])]), Some(false));
        assert_eq!(same(&[]), None);
    }

    #[test]
    fn a_change_is_named_by_what_changed() {
        let mut life = None;
        let mut said = |next| follow(&mut life, next);
        assert_eq!(said(tick(7, "a", 10.0)), None);
        assert_eq!(said(tick(7, "a", 11.0)), None);
        assert_eq!(said(tick(7, "a", 9.0)), Some("uptime went back"));
        assert_eq!(said(tick(7, "b", 12.0)), Some("another boot_id"));
        // Откат к базовой точке не объясняет другую оболочку, даже если и uptime пошёл назад.
        assert_eq!(said(tick(8, "a", 1.0)), Some("another PID"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_may_open_for_a_minute_and_no_longer() {
        let after = |s| async move {
            sleep(Duration::from_secs(s)).await;
            Ok(())
        };
        assert_eq!(in_time(after(59)).await, Ok(()));
        assert_eq!(in_time(after(61)).await, Err("the session did not open in 60 s".into()));
    }

    #[test]
    fn only_a_whole_line_with_the_right_number_is_an_answer() {
        assert_eq!(answer(b"@ 3 2 7 a 10.5", 3), None);
        let whole = Tick { old: Some("2".into()), ..tick(7, "a", 10.5) };
        assert_eq!(answer(b"motd\n@ 3 2 7 a 10.5\n", 3), Some(Ok(whole)));
        assert_eq!(answer(b"@ 0 - 7 a 1\n", 0), Some(Ok(tick(7, "a", 1.0))));
        assert!(answer(b"@ 2 2 7 a 10.5\n", 3).unwrap().is_err());
    }

    #[test]
    fn a_word_is_typed_after_the_line_break() {
        assert_eq!((typed(1).as_str(), typed(23).as_str()), ("w1.", "\rw23."));
    }

    #[test]
    fn terminal_sequences_do_not_split_a_word() {
        assert_eq!(visible(b"\x1b[2;1Hw1\x1b[K\x1b(B.\x1b]0;title\x07\x1b=!"), "w1.!");
    }

    #[test]
    fn ssh_messages_lose_addresses_and_names() {
        let hidden = |line| nameless(line, "stand-name");
        assert_eq!(
            hidden("Connection to 10.1.2.3 closed by remote host."),
            "Connection to HOST closed by remote host."
        );
        assert_eq!(hidden("connect to host stand-name port 22: refused"), "connect to host HOST port 22: refused");
        assert_eq!(hidden("root@stand: Permission denied (publickey)."), "HOST Permission denied (publickey).");
        assert_eq!(hidden("closed by [fe80::1]:22"), "closed by HOST");
        // ssh печатает имя строчными, а в --to оно бывает любым.
        assert_eq!(nameless("host stand.invalid: refused", "Stand.Invalid"), "host HOST refused");
    }

    #[test]
    fn the_host_key_warning_is_never_the_reason() {
        let warning = "Warning: Permanently added '[stand]:22' (ED25519) to the list of known hosts.\r\n";
        assert_eq!(last_said(warning), "");
        assert_eq!(last_said(&format!("{warning}Permission denied\n\n")), "Permission denied");
    }
}
