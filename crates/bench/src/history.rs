//! Формат истории: одна строка JSON на операцию. Времена — часы bench, микросекунды.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Операция и то, что записано или прочитано. Записанные значения в пределах ключа не повторяются.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum Op {
    /// Запись регистра.
    Write(String),
    /// Чтение регистра; `null` — ключа нет.
    Read(Option<String>),
    /// Неидемпотентное дописывание в список (перевод в журнал, RPUSH).
    Append(String),
    /// Чтение всего списка.
    List(Vec<String>),
    /// Начальная сумма счетов.
    Fund(i64),
    /// Сумма счетов, увиденная одним согласованным чтением.
    Total(i64),
    /// Соединение оборвалось, значение — почему. Не операция: ключ пуст, верификатор её не судит.
    Closed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Сервер подтвердил.
    Ok,
    /// Точно не применена.
    Fail,
    /// Ответа нет: могла примениться, в том числе позже, а могла и нет.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub client: u32,
    pub conn: u32,
    #[serde(flatten)]
    pub op: Op,
    pub key: String,
    pub call_us: i64,
    /// Обязательно при `ok`; у `unknown` не учитывается.
    pub return_us: Option<i64>,
    pub outcome: Outcome,
}

/// Разбор файла истории. Битая строка, в том числе оборванная последняя, — ошибка, а не пропуск. Ответ раньше вызова —
/// тоже: часы нагрузки монотонные, она такого не пишет.
pub fn parse(text: &str) -> Result<Vec<Record>, String> {
    let history: Vec<Record> = jsonl(text)?;
    match history.iter().position(|r| r.return_us.is_some_and(|at| at < r.call_us)) {
        Some(n) => Err(format!("line {}: response before the call", n + 1)),
        None => Ok(history),
    }
}

/// То же для любого построчного JSON прогона.
pub fn jsonl<T: DeserializeOwned>(text: &str) -> Result<Vec<T>, String> {
    text.lines()
        .enumerate()
        .map(|(n, line)| serde_json::from_str(line).map_err(|e| format!("line {}: {e}", n + 1)))
        .collect()
}
