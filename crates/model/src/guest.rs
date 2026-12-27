//! Память машины вместе с учётом агента: её целиком уносит точка и получает поднятая из точки машина.

use crate::Call;

/// Больше запросов за прогон очередь не вмещает.
pub const REQUESTS: usize = 4;

/// Место пакета в очереди: нет его, ещё не запечатан или номер эпохи.
const ABSENT: u8 = 0;
const UNSEALED: u8 = u8::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Guest {
    pub boot: u8,
    /// Сколько запросов «прибавь 1» исполнено; ответ на запрос — новое значение.
    pub count: u8,
    /// Запуск агента; `term` и `sealed` он помнит только до перезапуска.
    pub run: u8,
    pub term: u8,
    pub sealed: u8,
    /// По значению ответа: где его пакет.
    queue: [u8; REQUESTS],
}

/// Выпущенное одним вызовом: наибольший ответ и наибольшая эпоха; нули — ничего.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub value: u8,
    pub epoch: u8,
}

impl Guest {
    /// Машина загрузилась заново: память пуста.
    pub fn booted(id: u8) -> Self {
        Self { boot: id, run: id, ..Self::default() }
    }

    /// Агент перезапустился: ядро отбросило очередь, `boot` прежний.
    pub fn restart_agent(&mut self, run: u8) {
        *self = Self { boot: self.boot, count: self.count, run, ..Self::default() };
    }

    pub fn handle_request(&mut self) {
        self.queue[usize::from(self.count)] = UNSEALED;
        self.count += 1;
    }

    /// TCP повторяет последний ответ, которого клиент не видел, если очередь его потеряла.
    pub fn retransmit(&mut self, seen: u8) -> bool {
        let lost = self.count > seen && self.queue[usize::from(self.count) - 1] == ABSENT;
        if lost {
            self.queue[usize::from(self.count) - 1] = UNSEALED;
        }
        lost
    }

    pub fn holds(&self) -> bool {
        self.queue.iter().any(|&at| at != ABSENT)
    }

    /// Есть ли запечатанное и не выпущенное.
    pub fn holds_sealed(&self) -> bool {
        self.queue.iter().any(|&at| at != ABSENT && at != UNSEALED)
    }

    /// Граница эпохи: всё незапечатанное получает её номер.
    pub fn close(&mut self, epoch: u8) {
        self.sealed = epoch;
        self.queue.iter_mut().filter(|at| **at == UNSEALED).for_each(|at| *at = epoch);
    }

    /// `Seal`. Повтор той же эпохи границу не двигает.
    pub fn seal(&mut self, term: u8, epoch: u8) -> bool {
        if term < self.term {
            return false;
        }
        self.term = term;
        if epoch > self.sealed {
            self.close(epoch);
        }
        epoch == self.sealed
    }

    /// `Release`; `run: None` — порча: агент не сверяет, кто запечатал эпоху.
    pub fn release(&mut self, term: u8, epoch: u8, run: Option<u8>) -> Output {
        if term != self.term || epoch > self.sealed || run.is_some_and(|run| run != self.run) {
            return Output::default();
        }
        self.drain(epoch)
    }

    /// `Promote`: выпускает запечатанное, только если последняя запечатанная эпоха — эта. `None` — отказ.
    pub fn promote(&mut self, term: u8, epoch: u8) -> Option<Output> {
        if term < self.term {
            return None;
        }
        self.term = term;
        (epoch == self.sealed).then(|| self.drain(epoch))
    }

    /// Не изменит ли этот вызов ничего, когда бы он ни дошёл. Новые пакеты получают номер больше `sealed`, а забыть его
    /// агент может только с перезапуском, то есть и с новым `run`. `term` не в счёт: чужого машине не шлют.
    pub fn ignores(&self, call: Call, restarts: bool) -> bool {
        let sealed = |upto: u8| self.queue.iter().any(|&at| at != ABSENT && at <= upto);
        match call {
            Call::Seal { epoch, .. } => epoch <= self.sealed && !restarts,
            Call::Release { epoch, run, .. } => run != self.run || !sealed(epoch),
            Call::Promote { epoch, .. } => epoch != self.sealed || !sealed(epoch),
            Call::Status => true,
        }
    }

    fn drain(&mut self, upto: u8) -> Output {
        let mut out = Output::default();
        for (at, value) in self.queue.iter_mut().zip(1..) {
            if *at != ABSENT && *at <= upto {
                out = Output { value, epoch: out.epoch.max(*at) };
                *at = ABSENT;
            }
        }
        out
    }
}
