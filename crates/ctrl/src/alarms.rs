//! Тревоги одной защиты: у каждой причины своя, в журнале и `Unit.alarm` — текст всех поднятых.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use contracts::lazarus::Alarm;
use contracts::lazarus::event::What;

use crate::fleet::lock;
use crate::journal::Journal;

/// Причина тревоги; порядок — порядок текстов.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Cause {
    /// Резервный воркер там же, где машина.
    Standby,
    /// Стоянки нет или порты на неё не переведены.
    Parking,
    /// Шаг failover не выходит, в том числе новая машина не запускается.
    Failover,
    /// Точка не становится готовой.
    Capture,
    /// Окно поколения стало полной компактификацией, или в окне без точек потеряли машину.
    Full,
}

#[derive(Clone)]
pub(crate) struct Alarms {
    journal: Arc<Journal>,
    unit: String,
    raised: Arc<Mutex<BTreeMap<Cause, String>>>,
}

impl Alarms {
    pub(crate) fn new(journal: Arc<Journal>, unit: String) -> Self {
        Self { journal, unit, raised: Arc::default() }
    }

    /// Поднимает тревогу этой причины с таким текстом или снимает её; без перемен в журнал ничего не идёт.
    pub(crate) fn set(&self, cause: Cause, text: Option<String>) {
        self.change(|raised| match text {
            Some(text) => drop(raised.insert(cause, text)),
            None => drop(raised.remove(&cause)),
        });
    }

    /// Снимает все: они были о машине, которой больше нет.
    pub(crate) fn clear(&self) {
        self.change(BTreeMap::clear);
    }

    fn change(&self, change: impl FnOnce(&mut BTreeMap<Cause, String>)) {
        let mut raised = lock(&self.raised);
        let text = |raised: &BTreeMap<Cause, String>| raised.values().cloned().collect::<Vec<_>>().join("; ");
        let before = text(&raised);
        change(&mut raised);
        let after = text(&raised);
        if before == after {
            return;
        }
        // Под замком: записи двух причин не должны обогнать друг друга.
        let up = !after.is_empty();
        let text = if up { after } else { before };
        self.journal.record(&self.unit, What::Alarm(Alarm { text, raised: up }));
    }
}
