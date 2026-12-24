//! `Cluster/Events`: подписка с позиции, которая переживает обрывы.

use std::time::Duration;

use tokio::sync::mpsc;
use tonic::Status;
use virtax::Client;
use virtax_control_api::cluster::{Event, EventsRequest, event::What, node_health::To};

use crate::cloud::Failure;

/// Пауза перед новой подпиской — догадка, не замер.
const RETRY: Duration = Duration::from_millis(100);

/// Что из событий кластера нужно контроллеру. Может прийти повторно.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudEvent {
    /// Часть событий могла пройти мимо (начало подписки или позиция устарела): перечитать состояние через `Get` и `List`.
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
    /// Машина удалена, переехала или сменила фазу.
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

/// Позиция после ошибки потока. Отказ, который повтор не исправит, считаем устаревшей позицией: как virtax 0.1.18 называет
/// её, неизвестно (догадка).
fn resume(position: Option<u64>, status: Status) -> Option<u64> {
    match Failure::from(virtax::Error::from(status)) {
        Failure::Retry(_) => position,
        Failure::Refused(_) => None,
    }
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
            position = resume(position, status);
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
    if position.is_none() && tell.send(CloudEvent::Reread).await.is_err() {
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
    use super::*;

    #[test]
    fn the_last_number_is_asked_again() {
        assert_eq!(after(None), None);
        assert_eq!(after(Some(8)), Some(7));
    }

    #[test]
    fn a_broken_stream_keeps_the_position_and_a_refusal_drops_it() {
        assert_eq!(resume(Some(8), Status::unavailable("обрыв")), Some(8));
        assert_eq!(resume(Some(8), Status::unknown("h2")), Some(8));
        assert_eq!(resume(Some(8), Status::out_of_range("позиция вытеснена")), None);
    }
}
