//! `Cluster/Events`: подписка с позиции, которая переживает обрывы. Историю узел хранит не всю и теряет при перезапуске,
//! а устаревший `after` принимает без отказа, поэтому после каждой подписки состояние перечитывают.

use std::time::Duration;

use tokio::sync::mpsc;
use tonic::Status;
use virtax::Client;
use virtax_control_api::cluster::{Event, EventsRequest, changed::Of, event::What, node_health::To};

/// Пауза перед новой подпиской — догадка, не замер.
const RETRY: Duration = Duration::from_millis(100);

/// Что из событий кластера нужно контроллеру. Может прийти повторно.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudEvent {
    /// Подписка начата или возобновлена, часть событий могла пройти мимо: перечитать состояние через `Get` и `List`.
    Reread,
    PointReady {
        machine: String,
        point: String,
    },
    PointFailed {
        machine: String,
        point: String,
        why: String,
    },
    /// Машина удалена, переехала, сменила фазу или что-то ещё в записи, в том числе `waiting`.
    Machine {
        machine: String,
    },
    NodeHealth {
        node: String,
        alive: bool,
    },
    /// Узел пришёл или ушёл.
    Nodes,
}

fn read(event: Event) -> Option<CloudEvent> {
    Some(match event.what? {
        What::PointReady(e) => CloudEvent::PointReady { machine: e.of, point: e.point },
        What::PointFailed(e) => CloudEvent::PointFailed { machine: e.of, point: e.point, why: e.why },
        What::MachineRemoved(e) => CloudEvent::Machine { machine: e.machine },
        What::MachineMoved(e) => CloudEvent::Machine { machine: e.machine },
        What::MachinePhase(e) => CloudEvent::Machine { machine: e.machine },
        What::Changed(e) if e.of() == Of::Machine => CloudEvent::Machine { machine: e.id },
        What::NodeHealth(e) => {
            let alive = e.to() == To::Alive;
            CloudEvent::NodeHealth { node: e.node, alive }
        }
        What::NodeJoined(_) | What::NodeLeft(_) => CloudEvent::Nodes,
        _ => return None,
    })
}

/// У событий одного коммита номер общий, и все ли они дошли, по потоку не видно: номер последнего берём заново.
fn after(position: Option<u64>) -> Option<u64> {
    position.map(|at| at.saturating_sub(1))
}

pub(crate) async fn follow(client: Client, tell: mpsc::Sender<CloudEvent>) {
    let mut position = None;
    loop {
        let ended = tokio::select! {
            () = tell.closed() => return,
            ended = subscription(&client, &mut position, &tell) => ended,
        };
        if let Err(status) = ended {
            tracing::warn!(%status, ?position, "поток событий кластера оборвался");
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Одна подписка до её конца.
async fn subscription(
    client: &Client,
    position: &mut Option<u64>,
    tell: &mpsc::Sender<CloudEvent>,
) -> Result<(), Status> {
    let request = EventsRequest { after: after(*position), follow: Some(true), machine: None, node: None };
    let mut events = client.services().cluster.clone().events(request).await?.into_inner();
    // Ошибка отправки — получателя больше нет, это увидит `follow`.
    if tell.send(CloudEvent::Reread).await.is_err() {
        return Ok(());
    }
    while let Some(event) = events.message().await? {
        *position = Some(event.at);
        if let Some(event) = read(event)
            && tell.send(event).await.is_err()
        {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use virtax_control_api::cluster::{Changed, MachineMoved, MachineRemoved, NodeHealth, NodeJoined, NodeLeft};

    use super::*;

    #[test]
    fn the_last_number_is_asked_again() {
        assert_eq!(after(None), None);
        assert_eq!(after(Some(8)), Some(7));
    }

    #[test]
    fn change_of_a_machine_is_read_again_and_of_a_port_is_not() {
        let changed = |of: Of| {
            let changed = Changed { of: of.into(), id: "m".to_owned(), gone: false };
            read(Event { at: 1, time: None, what: Some(What::Changed(changed)) })
        };
        assert_eq!(changed(Of::Machine), Some(CloudEvent::Machine { machine: "m".to_owned() }));
        assert_eq!(changed(Of::Port), None);
    }

    // Поломка: в `read` нет строки одного из этих событий. Проверено на каждой из четырёх: тест красный.
    #[test]
    fn removed_and_moved_machines_and_nodes_that_come_and_go_are_told() {
        let (machine, node) = ("m".to_owned(), "worker-3".to_owned());
        let (from, to) = ("worker-1".to_owned(), "worker-2".to_owned());
        let of_machine = CloudEvent::Machine { machine: machine.clone() };
        for (what, told) in [
            (What::MachineRemoved(MachineRemoved { machine: machine.clone() }), of_machine.clone()),
            (What::MachineMoved(MachineMoved { machine, from, to }), of_machine),
            (What::NodeJoined(NodeJoined { node: node.clone() }), CloudEvent::Nodes),
            (What::NodeLeft(NodeLeft { node }), CloudEvent::Nodes),
        ] {
            assert_eq!(read(Event { at: 1, time: None, what: Some(what.clone()) }), Some(told), "{what:?}");
        }
    }

    #[test]
    fn node_health_says_whether_the_node_is_alive() {
        for (to, alive) in [(To::Alive, true), (To::Dead, false)] {
            let health = NodeHealth { node: "worker-1".to_owned(), to: to.into() };
            let event = Event { at: 1, time: None, what: Some(What::NodeHealth(health)) };
            assert_eq!(read(event), Some(CloudEvent::NodeHealth { node: "worker-1".to_owned(), alive }));
        }
    }
}
