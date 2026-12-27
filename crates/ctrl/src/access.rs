//! Кого пускать на порт контроллера (ADR-0007, ADR-0013, ADR-0014): сертификат из файлов, токен в метаданных и список
//! адресов воркеров.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::Path;

use tonic::Status;
use tonic::metadata::MetadataMap;
use tonic::transport::{Identity, ServerTlsConfig};

/// TLS сервера из файлов PEM. Сертификат выписан на имя `lazarus-ctrl` (ADR-0014).
pub fn server_tls(cert: &Path, key: &Path) -> io::Result<ServerTlsConfig> {
    // Пути в отказе нет: вместо него в переменную могли положить сам PEM, то есть закрытый ключ.
    let read = |name: &str, path: &Path| {
        std::fs::read(path).map_err(|e| io::Error::new(e.kind(), format!("{name}: файл не читается: {e}")))
    };
    Ok(ServerTlsConfig::new()
        .identity(Identity::from_pem(read("LAZARUS_TLS_CERT", cert)?, read("LAZARUS_TLS_KEY", key)?)))
}

/// Токен одного сервиса. `Debug` нет нарочно: в журнал он не попадает.
pub struct Token(Vec<u8>);

impl Token {
    /// Пустой токен пустил бы любого с пустым `Bearer`, поэтому его не бывает.
    pub fn new(secret: &str) -> Option<Self> {
        (!secret.is_empty()).then(|| Self(secret.as_bytes().to_vec()))
    }

    /// `authorization: Bearer <токен>`, иначе `UNAUTHENTICATED`.
    pub fn check(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let given = metadata.get("authorization").and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
        match given {
            Some(given) if self.matches(given) => Ok(()),
            _ => Err(Status::unauthenticated("this service needs its own token")),
        }
    }

    /// Время зависит только от длины присланного: ни место расхождения, ни длина секрета по нему не видны.
    fn matches(&self, given: &[u8]) -> bool {
        let mut differs = self.0.len() ^ given.len();
        for (i, byte) in given.iter().enumerate() {
            differs |= usize::from(byte ^ self.0[i % self.0.len()]);
        }
        std::hint::black_box(differs) == 0
    }
}

/// Какой воркер сидит за каким адресом. Пустой список никого не пускает.
#[derive(Debug, Default)]
pub struct Workers(HashMap<IpAddr, String>);

impl Workers {
    /// `nodes` — имя и `at` каждого воркера из `Cluster/Nodes`. `table` — `LAZARUS_WORKER_ADDRS` вида
    /// `worker-0=10.0.0.20,worker-1=10.0.0.21`: воркер из таблицы сверяется только по ней, остальные — по `at`.
    pub fn new(table: &str, nodes: &[(String, String)]) -> Result<Self, String> {
        let listed = entries(table)?;
        for (i, &(name, _)) in listed.iter().enumerate() {
            if !nodes.iter().any(|(node, _)| node == name) {
                return Err(refused(i, "такого воркера в кластере нет"));
            }
            if listed[..i].iter().any(|&(other, _)| other == name) {
                return Err(refused(i, &format!("воркер {name} записан дважды")));
            }
        }
        let rest: Vec<_> = nodes
            .iter()
            .filter(|(node, _)| !listed.iter().any(|(name, _)| name == node))
            .map(|(node, at)| match at.parse::<IpAddr>() {
                Ok(ip) => Ok((node.as_str(), ip)),
                Err(_) => Err(format!("воркер {node}: «{at}» — не IP-адрес")),
            })
            .collect::<Result<_, _>>()?;
        let mut workers = HashMap::new();
        for (name, ip) in listed.into_iter().chain(rest) {
            if let Some(other) = workers.insert(ip.to_canonical(), name.to_owned())
                && other != name
            {
                return Err(format!("адрес {ip} и у {other}, и у {name}: не понять, чей поток"));
            }
        }
        Ok(Self(workers))
    }

    /// Вид `LAZARUS_WORKER_ADDRS` — то, что проверяется до чтения узлов.
    pub fn check(table: &str) -> Result<(), String> {
        entries(table).map(drop)
    }

    pub fn at(&self, address: IpAddr) -> Option<&str> {
        self.0.get(&address.to_canonical()).map(String::as_str)
    }
}

/// Пары «имя, адрес» из `LAZARUS_WORKER_ADDRS`.
fn entries(table: &str) -> Result<Vec<(&str, IpAddr)>, String> {
    let listed = table.split(',').map(str::trim).filter(|e| !e.is_empty());
    listed
        .enumerate()
        .map(|(i, entry)| {
            let (name, address) = entry.split_once('=').ok_or_else(|| refused(i, "нужно имя=адрес"))?;
            let ip = address.trim().parse().map_err(|_| refused(i, "после «=» не IP-адрес"))?;
            Ok((name.trim(), ip))
        })
        .collect()
}

/// Самой записи в отказе нет: в таблицу по ошибке мог попасть токен.
fn refused(entry: usize, why: &str) -> String {
    format!("LAZARUS_WORKER_ADDRS, запись {}: {why}", entry + 1)
}
