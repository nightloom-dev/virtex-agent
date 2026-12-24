//! Общее тестам бинаря и модели экрана.

use contracts::lazarus::{State, Unit};

pub fn unit(state: State) -> Unit {
    Unit {
        unit: "mch_a".into(),
        machine: "mch_a".into(),
        name: "redis".into(),
        state: state.into(),
        worker: "worker-1".into(),
        standby: "worker-2".into(),
        term: 2,
        epoch: 40,
        chain: 7,
        ..Unit::default()
    }
}
