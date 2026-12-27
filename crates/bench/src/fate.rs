//! Судьба значений регистра и списка: какие чтения их не увидели, вернулись ли они потом и чем это доказано.
//!
//! Работа растёт как история и число разных аномалий, а не как «пропавшие записи × чтения»: пары не хранятся, а у значений с
//! одинаковым будущим судьба считается один раз (docs/modules/bench-check.md, «Скорость»).

use std::collections::HashMap;

pub(crate) const NEVER: i64 = i64::MAX;
pub(crate) const ALWAYS: i64 = i64::MIN;

pub(crate) struct Write {
    pub call: i64,
    /// Ответ на подтверждённую запись, иначе `NEVER`.
    pub ack: i64,
    pub failed: bool,
    /// С какого момента значение точно есть: подтверждение или первое чтение.
    pub since: i64,
    /// Самый поздний вызов среди записи и чтений этого значения.
    pub last_call: i64,
    /// Самый поздний ответ среди чтений этого значения, `ALWAYS` — не читали.
    pub last_ret: i64,
}

/// Чтение регистра: `value` — место прочитанного в списке значений, `None` — пусто.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Look {
    pub call: i64,
    pub ret: i64,
    pub value: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fate {
    /// Вызов первого чтения, которое обязано было увидеть значение и не увидело.
    pub first_lack: i64,
    /// Самый ранний ответ среди таких чтений.
    pub gone: i64,
    /// Самый поздний вызов среди чтений, по которым значение цело.
    pub alive: i64,
    /// Цело и после первого пропуска; после последнего; между двумя пропусками.
    pub again: bool,
    pub returned: bool,
    pub between: bool,
}

/// Крайние вызовы и ответы нескольких чтений.
#[derive(Clone, Copy)]
struct Bounds {
    first_call: i64,
    last_call: i64,
    first_ret: i64,
    last_ret: i64,
}

impl Bounds {
    const EMPTY: Self = Self { first_call: NEVER, last_call: ALWAYS, first_ret: NEVER, last_ret: ALWAYS };

    fn add(self, call: i64, ret: i64) -> Self {
        Self {
            first_call: self.first_call.min(call),
            last_call: self.last_call.max(call),
            first_ret: self.first_ret.min(ret),
            last_ret: self.last_ret.max(ret),
        }
    }
}

/// Что стало с целым значением после некоторого ответа: самый поздний вызов чтения, по которому оно цело, и пропуски, после
/// которых таких чтений уже нет.
#[derive(Clone, Copy)]
struct Tail {
    alive: i64,
    open: Bounds,
}

/// Миг и оставшееся после него: `since` самого нового из значений старше нашего и вызов самой ранней записи новее нашего —
/// среди тех, что ещё прочитают. Больше ничего о будущем значения знать не нужно, если само оно уже не вернётся: пустота —
/// пропуск для всех.
type Future = (i64, Option<i64>, Option<i64>);

/// Все чтения одного регистра.
pub(crate) struct Register<'a> {
    /// По порядку `since`.
    writes: &'a [&'a Write],
    /// По порядку вызовов.
    looks: &'a [Look],
    /// Они же по порядку ответов.
    by_ret: Vec<Look>,
    /// Самый ранний вызов среди чтений, которые в `by_ret` стоят после этого.
    flying: Vec<i64>,
    /// `!since` прочитанного, по порядку вызовов чтений: чем старее значение, тем больше.
    age: Peaks,
    /// Последний ответ со значением: от нового `since` к старому и по порядку вызовов записей.
    older: Peaks,
    newer: Peaks,
    calls: Vec<i64>,
    fates: HashMap<Future, Option<Fate>>,
    tails: HashMap<Future, Tail>,
}

impl<'a> Register<'a> {
    pub fn new(writes: &'a [&'a Write], looks: &'a [Look]) -> Self {
        let mut by_ret = looks.to_vec();
        by_ret.sort_by_key(|r| r.ret);
        let mut flying = vec![NEVER; by_ret.len()];
        for i in (1..by_ret.len()).rev() {
            flying[i - 1] = flying[i].min(by_ret[i].call);
        }
        let mut by_call: Vec<&Write> = writes.to_vec();
        by_call.sort_by_key(|w| w.call);
        Self {
            writes,
            looks,
            by_ret,
            flying,
            age: Peaks::new(looks.iter().map(|r| !r.value.map_or(ALWAYS, |x| writes[x].since)).collect()),
            older: Peaks::new(writes.iter().rev().map(|w| w.last_ret).collect()),
            newer: Peaks::new(by_call.iter().map(|w| w.last_ret).collect()),
            calls: by_call.iter().map(|w| w.call).collect(),
            fates: HashMap::new(),
            tails: HashMap::new(),
        }
    }

    /// Прочитанное старше `below` — пропуск значения. Старше — появилось не позже него и до последнего его чтения: из двух
    /// значений в цикле новее то, что увидено позже, так одна аномалия называется один раз.
    fn below(w: &Write) -> i64 {
        w.last_call.min(w.since + 1)
    }

    fn future(&self, w: &Write, after: i64) -> Future {
        let from = self.writes.len() - self.writes.partition_point(|x| x.since < Self::below(w));
        let old = self.older.next(from, after).map(|i| self.writes[self.writes.len() - 1 - i].since);
        (after, old, self.next_newer(w, after).map(|i| self.calls[i]))
    }

    /// Самая ранняя запись новее значения, которую ещё прочитают после `after`: место в `calls`.
    fn next_newer(&self, w: &Write, after: i64) -> Option<usize> {
        self.newer.next(self.calls.partition_point(|c| *c <= w.since), after)
    }

    /// Судьба значения `v`; `None` — пропусков нет или все они опровергнуты.
    pub fn fate(&mut self, v: usize) -> Option<Fate> {
        let w = self.writes[v];
        let mut first = self.looks.partition_point(|r| r.call <= w.since);
        loop {
            first = self.age.next(first, !Self::below(w))?;
            if self.looks[first].value != Some(v) {
                break;
            }
            first += 1;
        }
        // Само больше не вернётся: судьба зависит только от того, что ещё прочитают.
        let start = self.looks[first].call - 1;
        let future = (w.last_ret <= start).then(|| self.future(w, start));
        if let Some(known) = future.and_then(|f| self.fates.get(&f)) {
            return *known;
        }
        let fate = self.follow(v, first);
        self.fates.extend(future.map(|f| (f, fate)));
        fate
    }

    /// Идёт по ответам от первого пропуска.
    ///
    /// Цело — вернулось оно само или более новое, записанное поверх него. Поверх — значит, к этой записи все пропуски
    /// опровергнуты таким же чтением или их не было; более новое не поверх — тоже пропуск. Если первым после пропуска
    /// вернулось более новое значение, то пропуск — его аномалия, а не этого: одна называется один раз.
    fn follow(&mut self, v: usize, first: usize) -> Option<Fate> {
        let (w, start) = (self.writes[v], self.looks[first].call);
        let below = Self::below(w);
        let since = |r: &Look| r.value.map_or(ALWAYS, |x| self.writes[x].since);
        let missed = |r: &Look| r.call > w.since && since(r) < below && r.value != Some(v);
        let (mut alive, mut lacks): (Vec<Look>, Vec<Look>) = (Vec::new(), Vec::new());
        // До какого ответа длились пропуски, начатые не позже `t`: заведомые (в том числе ещё висящие) и найденные здесь. И
        // самый поздний вызов среди чтений из `alive`, закончившихся не позже `t`.
        let (mut known, mut found, mut calls) = (Ladder::default(), Ladder::default(), Ladder::default());
        let (mut next, mut gone) = (first, None);
        // Какого рода последнее чтение и первое из таких подряд, которое целиком позже всех чтений другого рода.
        let (mut whole, mut sure): (bool, Option<Look>) = (false, None);
        let mut passed: Vec<(Future, usize)> = Vec::new();
        // До этого ответа остановиться не даст запись, сделанная раньше `sure`: её ещё прочитают.
        let mut busy = w.last_ret;
        let mut tail = None;
        for i in self.by_ret.partition_point(|r| r.ret < start)..self.by_ret.len() {
            let read = self.by_ret[i];
            let same = read.value == Some(v);
            let lack = missed(&read);
            let fine = if same || lack {
                same
            } else {
                let Some(x) = read.value.map(|x| self.writes[x]).filter(|x| x.call > w.since) else { continue };
                while let Some(r) = self.looks.get(next).filter(|r| r.call <= x.since) {
                    if missed(r) {
                        known.push(r.call, r.ret);
                    }
                    next += 1;
                }
                // Последний пропуск, который мог случиться раньше записи `x`, и чтение после него, но до неё.
                let lacked = known.best(x.since).max(found.best(x.since));
                lacked.is_none_or(|until| calls.best(x.call - 1).is_some_and(|call| call > until))
            };
            if fine != whole {
                (whole, sure) = (fine, None);
            }
            let other = if fine { &lacks } else { &alive }.last().map(|r| r.ret);
            if sure.is_none() && other.is_none_or(|ret| ret < read.call) {
                sure = Some(read);
            }
            if fine {
                alive.push(read);
                calls.push(read.ret, read.call);
            } else {
                lacks.push(read);
                if lack {
                    gone = gone.or(Some(read.ret));
                } else {
                    found.push(read.call, read.ret);
                }
            }

            // Можно ли дальше не идти: само значение уже не вернётся, а остальное прочитают из записанного после `sure`.
            let (Some(sure), Some(_)) = (sure, gone) else { continue };
            let tied = self.by_ret.get(i + 1).is_some_and(|r| r.ret == read.ret);
            if tied || read.ret < busy {
                continue;
            }
            if let Some(x) = self.next_newer(w, read.ret).filter(|x| self.calls[*x] <= sure.ret) {
                busy = self.newer.at(x);
                continue;
            }
            if whole {
                // Прошлые пропуски ничего не решают: дальше всё как у любого другого целого значения с тем же будущим.
                // Висящий пропуск, начатый не позже записи прочитанного сейчас, целым его не оставил бы (`known`).
                let future = self.future(w, read.ret);
                tail = self.tails.get(&future).copied();
                if tail.is_some() {
                    break;
                }
                passed.push((future, alive.len()));
            } else if self.flying[i] >= sure.call {
                // Дальше одни пропуски, и ни один не начался раньше уже известного.
                break;
            }
        }

        let last = |reads: &[Look]| reads.iter().map(|r| r.call).fold(ALWAYS, i64::max);
        let mut tail = tail.unwrap_or_else(|| {
            let after = last(&alive);
            let open = lacks.iter().filter(|r| r.ret >= after).fold(Bounds::EMPTY, |b, r| b.add(r.call, r.ret));
            Tail { alive: ALWAYS, open }
        });
        let mut end = alive.len();
        for (future, n) in passed.into_iter().rev() {
            tail.alive = tail.alive.max(last(&alive[n..end]));
            self.tails.insert(future, tail);
            end = n;
        }
        let latest = tail.alive.max(last(&alive[..end]));

        // Чтение более нового само пропажи не доказывает: могло случиться и до неё. Если после заведомых пропусков значение
        // уже не видели, хватает их.
        let gone = gone?;
        if latest <= gone {
            let (again, returned, between) = (false, false, false);
            return Some(Fate { first_lack: start, gone, alive: latest, again, returned, between });
        }
        let own = lacks.iter().filter(|lack| {
            let after = alive.partition_point(|r| r.ret <= lack.ret);
            alive[after..].iter().find(|r| r.call > lack.ret).is_some_and(|r| r.value == Some(v))
        });
        let lacked = own.fold(tail.open, |b, r| b.add(r.call, r.ret));
        (lacked.first_ret != NEVER).then(|| Fate {
            first_lack: lacked.first_call,
            gone: lacked.first_ret,
            alive: latest,
            again: latest > lacked.first_ret,
            returned: latest > lacked.last_ret,
            between: alive.iter().any(|r| r.call > lacked.first_ret && r.ret < lacked.last_call),
        })
    }
}

/// Все чтения одного списка: каждое — вызов и ответ, по порядку вызовов.
pub(crate) struct Lists<'a> {
    looks: &'a [(i64, i64)],
    /// Места в `looks` по порядку ответов.
    by_ret: Vec<usize>,
    /// Кто последним отметил чтение как своё.
    owner: Vec<usize>,
}

impl<'a> Lists<'a> {
    pub fn new(looks: &'a [(i64, i64)]) -> Self {
        let mut by_ret: Vec<usize> = (0..looks.len()).collect();
        by_ret.sort_by_key(|i| looks[*i].1);
        Self { looks, by_ret, owner: vec![usize::MAX; looks.len()] }
    }

    /// Судьба значения `v`, которое точно есть с `since`, а видели его чтения `own`: пропуск — любое другое чтение после
    /// `since`. `None` — пропусков нет.
    pub fn fate(&mut self, v: usize, since: i64, own: &[usize]) -> Option<Fate> {
        own.iter().for_each(|i| self.owner[*i] = v);
        let lack = |i: &usize| self.looks[*i].0 > since && self.owner[*i] != v;
        let all = self.looks.partition_point(|r| r.0 <= since)..self.looks.len();
        let first_lack = self.looks[all.clone().find(lack)?].0;
        let last_lack = self.looks[all.clone().rfind(lack)?].0;
        let ended = self.by_ret.partition_point(|i| self.looks[*i].1 <= since);
        let gone = self.looks[*self.by_ret[ended..].iter().find(|i| lack(i))?].1;
        let until = self.looks[*self.by_ret.iter().rfind(|i| lack(i))?].1;
        let own = || own.iter().map(|i| self.looks[*i]);
        let alive = own().map(|r| r.0).fold(ALWAYS, i64::max);
        let between = own().any(|(call, ret)| call > gone && ret < last_lack);
        Some(Fate { first_lack, gone, alive, again: alive > gone, returned: alive > until, between })
    }
}

/// Наибольшее `y` среди пар с `x <= t`. Каждая новая пара — не меньше всех прежних по `x` или по `y`.
#[derive(Default)]
struct Ladder(Vec<(i64, i64)>);

impl Ladder {
    fn push(&mut self, x: i64, y: i64) {
        while self.0.pop_if(|s| s.0 >= x && s.1 <= y).is_some() {}
        if self.0.last().is_none_or(|s| s.1 < y) {
            self.0.push((x, y));
        }
    }

    fn best(&self, t: i64) -> Option<i64> {
        self.0[..self.0.partition_point(|s| s.0 <= t)].last().map(|s| s.1)
    }
}

/// Дерево наибольших: ближайшее справа число больше данного — за логарифм.
struct Peaks(Vec<i64>);

impl Peaks {
    fn new(values: Vec<i64>) -> Self {
        let size = values.len().next_power_of_two();
        let mut tree = vec![ALWAYS; size];
        tree.extend(values);
        tree.resize(2 * size, ALWAYS);
        for i in (1..size).rev() {
            tree[i] = tree[2 * i].max(tree[2 * i + 1]);
        }
        Self(tree)
    }

    fn at(&self, i: usize) -> i64 {
        self.0[self.0.len() / 2 + i]
    }

    /// Первое место не раньше `from`, где число больше `t`.
    fn next(&self, from: usize, t: i64) -> Option<usize> {
        let size = self.0.len() / 2;
        let mut i = size + from;
        if from >= size {
            return None;
        }
        while self.0[i] <= t {
            // Вправо, а у правого края — вверх до ближайшего поворота.
            i += 1;
            if i.is_power_of_two() {
                return None;
            }
            i >>= i.trailing_zeros();
        }
        while i < size {
            i *= 2;
            i += usize::from(self.0[i] <= t);
        }
        Some(i - size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ladder_agrees_with_a_plain_search() {
        let mut rng = fastrand::Rng::with_seed(3);
        for _ in 0..2_000 {
            let mut pairs: Vec<(i64, i64)> = (0..rng.usize(0..8)).map(|_| (rng.i64(0..9), rng.i64(0..9))).collect();
            if rng.bool() {
                pairs.sort_by_key(|p| p.0)
            } else {
                pairs.sort_by_key(|p| p.1)
            }
            let mut ladder = Ladder::default();
            pairs.iter().for_each(|p| ladder.push(p.0, p.1));
            for t in -1..10 {
                assert_eq!(ladder.best(t), pairs.iter().filter(|p| p.0 <= t).map(|p| p.1).max(), "{pairs:?}, t={t}");
            }
        }
    }

    /// Судьба регистра по определению: все пропуски и все ответы подряд, без остановки и памяти о других значениях.
    fn plain(writes: &[&Write], looks: &[Look], v: usize) -> Option<Fate> {
        let w = writes[v];
        let since = |r: &Look| r.value.map_or(ALWAYS, |x| writes[x].since);
        let old = |r: &Look| since(r) <= w.since && since(r) < w.last_call;
        let missed = |r: &&Look| r.call > w.since && old(r) && r.value != Some(v);
        let missed: Vec<Look> = looks.iter().filter(missed).copied().collect();
        let (start, gone) = (missed.first()?.call, missed.iter().map(|r| r.ret).min()?);
        let (mut alive, mut lacks): (Vec<Look>, Vec<Look>) = (Vec::new(), missed.clone());
        let mut by_ret: Vec<Look> = looks.iter().filter(|r| r.ret >= start && r.value.is_some()).copied().collect();
        by_ret.sort_by_key(|r| r.ret);
        for read in by_ret {
            let x = writes[read.value.unwrap()];
            if read.value != Some(v) && x.call <= w.since {
                continue;
            }
            let until = lacks.iter().filter(|r| r.call <= x.since).map(|r| r.ret).max();
            let over = |until| alive.iter().any(|r| r.ret < x.call && r.call > until);
            let fine = read.value == Some(v) || until.is_none_or(over);
            if fine { &mut alive } else { &mut lacks }.push(read);
        }
        if alive.iter().all(|r| r.call <= gone) {
            lacks = missed;
        } else {
            lacks.retain(|k| alive.iter().find(|r| r.call > k.ret).is_none_or(|r| r.value == Some(v)));
        }
        let gone = lacks.iter().map(|r| r.ret).min()?;
        let (until, last) = (lacks.iter().map(|r| r.ret).max()?, lacks.iter().map(|r| r.call).max()?);
        Some(Fate {
            first_lack: lacks.iter().map(|r| r.call).min()?,
            gone,
            alive: alive.iter().map(|r| r.call).fold(ALWAYS, i64::max),
            again: alive.iter().any(|r| r.call > gone),
            returned: alive.iter().any(|r| r.call > until),
            between: alive.iter().any(|r| r.call > gone && r.ret < last),
        })
    }

    /// Записи подряд; читают чаще самое новое, иногда пустоту или любое старое; часть операций висит, иные подолгу.
    #[test]
    fn register_fates_agree_with_the_definition() {
        let mut rng = fastrand::Rng::with_seed(19);
        let mut seen = [0; 4];
        for _ in 0..6_000 {
            let (mut writes, mut looks, mut t): (Vec<Write>, Vec<Look>, i64) = (Vec::new(), Vec::new(), 0);
            let (long, odd) = (rng.i64(1..25), rng.u8(2..9));
            for _ in 0..rng.usize(2..50) {
                let hangs = if rng.u8(..8) == 0 { 90 } else { long };
                let (call, ret) = (t, t + rng.i64(0..hangs));
                t += rng.i64(1..12);
                if writes.is_empty() || rng.u8(..5) < 2 {
                    let ack = if rng.u8(..8) == 0 { NEVER } else { ret };
                    writes.push(Write { call, ack, failed: false, since: ack, last_call: call, last_ret: ALWAYS });
                    continue;
                }
                let value = match rng.u8(..odd) {
                    0 => None,
                    1 => Some(rng.usize(..writes.len())),
                    _ => Some(writes.len() - 1),
                };
                if let Some(w) = value.map(|x| &mut writes[x]) {
                    w.since = w.since.min(ret);
                    (w.last_call, w.last_ret) = (call, w.last_ret.max(ret));
                }
                looks.push(Look { call, ret, value });
            }
            let mut order: Vec<usize> = (0..writes.len()).filter(|i| writes[*i].since != NEVER).collect();
            order.sort_by_key(|i| writes[*i].since);
            for value in looks.iter_mut().filter_map(|r| r.value.as_mut()) {
                *value = order.iter().position(|i| i == value).unwrap();
            }
            let facts: Vec<&Write> = order.iter().map(|i| &writes[*i]).collect();
            let mut register = Register::new(&facts, &looks);
            for v in (0..facts.len()).rev() {
                let got = register.fate(v);
                assert_eq!(got, plain(&facts, &looks, v), "значение {v}, чтения {looks:?}");
                let Some(fate) = got else { continue };
                for (n, yes) in seen.iter_mut().zip([!fate.again, fate.again, fate.returned, fate.between]) {
                    *n += usize::from(yes);
                }
            }
        }
        assert!(seen.iter().all(|n| *n > 1_000), "почти ничего не пропадало: {seen:?}");
    }

    #[test]
    fn peaks_agree_with_a_plain_search() {
        let mut rng = fastrand::Rng::with_seed(5);
        for _ in 0..2_000 {
            let values: Vec<i64> = (0..rng.usize(0..20)).map(|_| rng.i64(0..9)).collect();
            let peaks = Peaks::new(values.clone());
            for (from, t) in (0..22).flat_map(|from| (-1..9).map(move |t| (from, t))) {
                let plain = (from..values.len()).find(|i| values[*i] > t);
                assert_eq!(peaks.next(from, t), plain, "{values:?}, from={from}, t={t}");
            }
        }
    }
}
