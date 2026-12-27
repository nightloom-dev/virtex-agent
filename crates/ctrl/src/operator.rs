//! Сервер `Operator` (ADR-0014): `Protect`, `Status` и `Events` для `cli` и `bench`, со своим токеном.

use std::sync::Arc;

use contracts::lazarus::event::What;
use contracts::lazarus::operator_server::{self, OperatorServer};
use contracts::lazarus::{Event, EventsRequest, ProtectAnswer, ProtectRequest, UnitsAnswer, UnitsRequest};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::access::Token;
use crate::fleet::Fleet;
use crate::journal::{Journal, now_us};

/// События, которые клиент ещё не забрал; дальше поток ждёт его.
const QUEUED: usize = 64;

pub struct Operator {
    token: Token,
    fleet: Arc<Fleet>,
}

impl Operator {
    /// Токен — свой, не токен хоста.
    pub fn new(token: Token, fleet: Arc<Fleet>) -> Self {
        Self { token, fleet }
    }

    /// Служба для того же `tonic::transport::Server`, что и `Link`.
    pub fn service(self) -> OperatorServer<Self> {
        OperatorServer::new(self)
    }
}

#[tonic::async_trait]
impl operator_server::Operator for Operator {
    type EventsStream = ReceiverStream<Result<Event, Status>>;

    async fn protect(&self, request: Request<ProtectRequest>) -> Result<Response<ProtectAnswer>, Status> {
        self.token.check(request.metadata())?;
        let ProtectRequest { machine, standby } = request.into_inner();
        let answered = self.fleet.protect(&machine, &standby).recv().await;
        answered
            .unwrap_or_else(|| Err(Status::failed_precondition("protection ended, the reason is in the events")))?;
        let unit = self.fleet.journal().units(&machine).into_iter().next();
        Ok(Response::new(ProtectAnswer { unit }))
    }

    async fn status(&self, request: Request<UnitsRequest>) -> Result<Response<UnitsAnswer>, Status> {
        self.token.check(request.metadata())?;
        let journal = self.fleet.journal();
        Ok(Response::new(UnitsAnswer {
            units: journal.units(&request.into_inner().unit),
            workers: self.fleet.workers(),
            run: journal.run().to_owned(),
            now_us: now_us(),
        }))
    }

    async fn events(&self, request: Request<EventsRequest>) -> Result<Response<Self::EventsStream>, Status> {
        self.token.check(request.metadata())?;
        let asked = request.into_inner();
        let journal = self.fleet.journal().clone();
        // Место другого запуска в этом журнале ничего не значит.
        let after = if asked.run == journal.run() { asked.after } else { 0 };
        let (tell, told) = mpsc::channel(QUEUED);
        tokio::spawn(send(journal, after, asked.follow, tell));
        Ok(Response::new(ReceiverStream::new(told)))
    }
}

/// Без `follow` — то, что было в журнале на момент вопроса. Если это уже вытеснено, `Missed` всё равно уходит: его
/// место бывает и дальше.
async fn send(journal: Arc<Journal>, mut after: u64, follow: bool, tell: mpsc::Sender<Result<Event, Status>>) {
    let mut grown = journal.grown();
    let end = if follow { u64::MAX } else { journal.last() };
    while after < end {
        let read = journal.read(after);
        if read.is_empty() {
            if !follow {
                return;
            }
            tokio::select! {
                // Отправитель журнала жив, пока жив `journal`.
                _ = grown.changed() => continue,
                () = tell.closed() => return,
            }
        }
        for event in read {
            after = event.at;
            let past_end = after > end && !matches!(event.what, Some(What::Missed(_)));
            if past_end || tell.send(Ok(event)).await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use contracts::lazarus::{Alarm, Missed};

    use super::*;

    fn record(journal: &Journal, events: u64) {
        for _ in 0..events {
            journal.record("m", What::Alarm(Alarm::default()));
        }
    }

    /// Читатель без `follow` берёт первое событие из 1000 и замирает, пока пишется ещё `more`; отдаёт всё полученное.
    async fn stalled(more: u64) -> Vec<Event> {
        let journal = Arc::new(Journal::default());
        record(&journal, 1000);
        let (tell, mut told) = mpsc::channel(QUEUED);
        tokio::spawn(send(journal.clone(), 0, false, tell));
        let mut read = vec![told.recv().await.expect("первое").expect("событие")];
        record(&journal, more);
        while let Some(event) = told.recv().await {
            read.push(event.expect("событие"));
        }
        read
    }

    #[tokio::test]
    async fn reader_behind_the_whole_journal_is_told_what_it_missed() {
        let mut read = stalled(70_000).await;
        let last = read.pop().expect("Missed");
        let first = 71_000 - 65_536 + 1;
        assert_eq!((last.at, last.what), (first - 1, Some(What::Missed(Missed { first }))));
        assert!(read.iter().zip(1..).all(|(event, at)| event.at == at && at < 1000));
    }

    #[tokio::test]
    async fn reader_that_kept_up_gets_what_was_there_without_missed() {
        let read = stalled(10).await;
        assert_eq!(read.iter().map(|event| event.at).collect::<Vec<_>>(), (1..=1000).collect::<Vec<_>>());
        assert!(read.iter().all(|event| !matches!(event.what, Some(What::Missed(_)))));
    }
}
