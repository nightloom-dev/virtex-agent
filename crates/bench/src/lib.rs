//! Проверка истории операций — чистая логика без ввода-вывода (ADR-0009). Алгоритм и пределы — docs/modules/bench.md.

pub mod check;
pub mod cost;
mod fate;
pub mod history;
mod plot;
pub mod report;
pub mod summary;
