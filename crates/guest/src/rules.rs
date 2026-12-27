//! Что агент меняет в ядре гостя: правила `iptables` (ADR-0004, ADR-0013) и настройки TCP (ADR-0018, ADR-0020).
//!
//! Правила только добавляются: агент их не снимает ни при ошибке, ни при выходе. Есть правило — второй раз не ставится.

use std::io::ErrorKind;
use std::net::SocketAddrV4;
use std::path::Path;
use std::process::{Command, Output};

use contracts::QUEUE;

/// ADR-0018 и ADR-0020. Не записалось — только строка в журнал: на защиту вывода эти настройки не влияют.
pub fn tune_tcp() {
    for (name, value) in [("tcp_rto_max_ms", "1000"), ("tcp_retries2", "255"), ("tcp_min_tso_segs", "64")] {
        if let Err(e) = std::fs::write(format!("/proc/sys/net/ipv4/{name}"), value) {
            eprintln!("lazarus-guest: net.ipv4.{name} = {value} не записалось: {e}");
        }
    }
}

/// Весь исходящий IP — в очередь, кроме `lo` и `door`; IPv6 наружу отбрасывается (A-34, A-35). Исключения встают раньше
/// очереди, поэтому ни на одном шаге они не оказываются после неё.
pub fn install(door: SocketAddrV4) -> Result<(), String> {
    ensure("iptables", "-I", &["-o", "lo", "-j", "RETURN"])?;
    allow(door)?;
    let queue = QUEUE.to_string();
    ensure("iptables", "-A", &["-j", "NFQUEUE", "--queue-num", &queue])?;
    let v6 = ensure("ip6tables", "-A", &["!", "-o", "lo", "-j", "DROP"]);
    // В ядре без IPv6 наружу по нему ничего не уйдёт, и отказ `ip6tables` там не дыра.
    if Path::new("/proc/thread-self/net/if_inet6").exists() {
        v6?;
    }
    Ok(())
}

/// Хост переехал: новое исключение встаёт, старое снимается.
pub fn move_door(old: SocketAddrV4, new: SocketAddrV4) -> Result<(), String> {
    allow(new)?;
    let (ip, port) = (old.ip().to_string(), old.port().to_string());
    if old != new && run("iptables", "-C", &door_rule(&ip, &port))?.status.success() {
        check("iptables", &run("iptables", "-D", &door_rule(&ip, &port))?)?;
    }
    Ok(())
}

fn allow(door: SocketAddrV4) -> Result<(), String> {
    let (ip, port) = (door.ip().to_string(), door.port().to_string());
    ensure("iptables", "-I", &door_rule(&ip, &port))
}

fn door_rule<'a>(ip: &'a str, port: &'a str) -> [&'a str; 8] {
    ["-p", "tcp", "-d", ip, "--dport", port, "-j", "RETURN"]
}

fn ensure(program: &str, add: &str, rule: &[&str]) -> Result<(), String> {
    if run(program, "-C", rule)?.status.success() {
        return Ok(());
    }
    check(program, &run(program, add, rule)?)
}

fn check(program: &str, out: &Output) -> Result<(), String> {
    if out.status.success() {
        return Ok(());
    }
    Err(format!("{program}: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
}

/// Программа из образа лежит рядом с бинарём; запасной вариант — из `PATH`, сначала legacy: `nft … queue` гостевое ядро
/// virtax не принимает.
fn run(program: &str, action: &str, rule: &[&str]) -> Result<Output, String> {
    let beside = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join(program)));
    let legacy = format!("{program}-legacy");
    for path in beside.iter().map(|p| p.as_os_str()).chain([legacy.as_ref(), program.as_ref()]) {
        let out = Command::new(path).args(["-w", "5", "-t", "mangle", action, "POSTROUTING"]).args(rule).output();
        match out {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            out => return out.map_err(|e| format!("{program}: {e}")),
        }
    }
    Err(format!("{program}: neither next to the agent nor in PATH"))
}
