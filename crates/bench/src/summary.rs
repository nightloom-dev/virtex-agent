//! Сводка нагрузки `load-<имя>.json`: нагрузка её печатает, отчёт серии читает.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Group {
    /// Только keepalive, как в SPEC.
    Plain,
    /// Keepalive и предел паузы между повторами.
    Capped,
    NoKeepalive,
}

/// Что и когда случилось с клиентом, по часам bench.
#[derive(Debug, Serialize, Deserialize)]
pub struct Moment {
    pub at_us: i64,
    pub why: String,
}

#[derive(Serialize, Deserialize)]
pub struct Client {
    pub client: u32,
    pub group: Group,
    /// Подтверждённые записи.
    pub acked: u64,
    pub closed: Option<Moment>,
    /// Нагрузка `ssh`: когда оболочка ответила при открытии. В истории этого ответа нет, а перемену сравнивают и с ним.
    pub opened_us: Option<i64>,
    /// Нагрузка `ssh`: первый ответ оболочки, где сменилось то, что меняться не должно.
    pub changed: Option<Moment>,
    /// Самое долгое ожидание ответа, в том числе не дождавшееся.
    pub longest_us: i64,
    #[serde(skip)]
    pub latencies: Vec<i64>,
}

/// Причина `changed`, которую откат к базовой точке объясняет; остальные — «another PID» и «another boot_id».
pub const UPTIME_BACK: &str = "uptime went back";

/// Команды, на которые сервер ответил ошибкой.
#[derive(Default, Serialize, Deserialize)]
pub struct Refused {
    pub count: u64,
    pub first: Option<String>,
}

impl Refused {
    pub fn add(&mut self, why: String) {
        self.count += 1;
        self.first.get_or_insert(why);
    }
}

#[derive(Serialize, Deserialize)]
pub struct Summary {
    pub clients: Vec<Client>,
    pub acked: u64,
    pub seconds: f64,
    /// Подтверждённые операции, записи и чтения, в секунду.
    pub rps: f64,
    pub p50_us: Option<i64>,
    pub p95_us: Option<i64>,
    pub p99_us: Option<i64>,
    /// Ядро не приняло предел паузы: группа `capped` шла без него.
    pub capped_refused: Option<String>,
    pub refused: Refused,
    /// Ключи, которые итоговая сверка не прочитала; у `ssh` — необорванные сессии с keepalive, чью память проверить не
    /// вышло.
    pub unread: usize,
    /// Нагрузка `ssh`: PID и boot_id оболочек прежние, uptime не шёл назад. Поля нет — нагрузка не `ssh` или оболочка ни разу
    /// не ответила.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same: Option<bool>,
}

/// Ближайший ранг по отсортированным задержкам.
pub fn percentile(sorted: &[i64], p: usize) -> Option<i64> {
    sorted.get((sorted.len() * p).div_ceil(100).saturating_sub(1)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_is_the_nearest_rank() {
        let hundred: Vec<i64> = (1..=100).collect();
        assert_eq!([50, 95, 99].map(|p| percentile(&hundred, p)), [Some(50), Some(95), Some(99)]);
        assert_eq!([50, 95, 99].map(|p| percentile(&[10, 20, 30], p)), [Some(20), Some(30), Some(30)]);
        assert_eq!(percentile(&[], 50), None);
    }
}
