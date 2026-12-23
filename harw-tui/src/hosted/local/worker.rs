//! The one thread that talks to the local store of an opened mode. It returns
//! typed values only, because the interface language belongs to the thread
//! that draws.

use std::sync::{
    Arc,
    mpsc::{self, Receiver, Sender, TryRecvError},
};

use super::{
    Applied, Change, ChangeReview, Confirmed, LocalConnector, LocalError, LocalMode, LocalService,
    Private, Processor, Question, Record, RecordRow, Review, SpaceRow, Summary, ThreadRow, Turn,
    TurnRow,
};

pub(super) enum Request {
    Summary {
        thread: Option<Private>,
    },
    Models,
    Threads,
    /// With the text of the newest `shown` answered questions.
    Conversation {
        thread: Private,
        shown: usize,
    },
    Spaces,
    Records {
        space: Private,
    },
    Record {
        space: Private,
        fact: Private,
    },
    ReviewChange(Change),
    Apply(Change, ChangeReview),
    Prepare(Question),
    Confirm(Box<Review>),
}

pub(super) enum Reply {
    Opened(Result<Opened, LocalError>),
    Summary(Result<Summary, LocalError>),
    Models(Result<Vec<Processor>, LocalError>),
    Threads(Result<Vec<ThreadRow>, LocalError>),
    Conversation(Result<Conversation, LocalError>),
    Spaces(Result<Vec<SpaceRow>, LocalError>),
    Records(Result<Vec<RecordRow>, LocalError>),
    Record(Result<Record, LocalError>),
    Reviewed(Change, Result<ChangeReview, LocalError>),
    Applied(Applied),
    Prepared(Result<Box<Review>, LocalError>),
    Confirmed(Confirmed),
}

pub(super) struct Opened {
    pub(super) summary: Summary,
    pub(super) models: Result<Vec<Processor>, LocalError>,
}

pub(super) struct Conversation {
    /// Oldest first.
    pub(super) rows: Vec<Row>,
    /// Older questions that were not loaded.
    pub(super) older: usize,
}

pub(super) struct Row {
    pub(super) turn: TurnRow,
    pub(super) body: Body,
}

pub(super) enum Body {
    Text(Turn),
    Unreadable,
    Unanswered,
}

/// Result of one look at the channel.
pub(super) enum Polled {
    Reply(Reply),
    Empty,
    /// The thread is gone without a reply.
    Lost,
}

/// Dropping it closes both channels and never waits: a call may take
/// minutes. A reply that nobody receives any more is dropped and overwritten.
pub(super) struct Worker {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
}

impl Worker {
    /// The first reply is always [`Reply::Opened`]. `None` if no thread could
    /// be started.
    pub(super) fn open(connector: Arc<dyn LocalConnector>, mode: LocalMode) -> Option<Self> {
        let (requests, incoming) = mpsc::channel();
        let (outgoing, replies) = mpsc::channel();
        std::thread::Builder::new()
            .name("uia-local".into())
            .spawn(move || serve(&*connector, mode, &incoming, &outgoing))
            .ok()?;
        Some(Self { requests, replies })
    }

    /// Returns `false` if the thread is gone.
    pub(super) fn send(&self, request: Request) -> bool {
        self.requests.send(request).is_ok()
    }

    pub(super) fn poll(&self) -> Polled {
        match self.replies.try_recv() {
            Ok(reply) => Polled::Reply(reply),
            Err(TryRecvError::Empty) => Polled::Empty,
            Err(TryRecvError::Disconnected) => Polled::Lost,
        }
    }
}

fn serve(
    connector: &dyn LocalConnector,
    mode: LocalMode,
    requests: &Receiver<Request>,
    replies: &Sender<Reply>,
) {
    let opened = connector.open(mode).and_then(|mut service| {
        let summary = service.summary(None)?;
        let models = service.models();
        Ok((service, Opened { summary, models }))
    });
    let mut service = match opened {
        Ok((service, opened)) => {
            if replies.send(Reply::Opened(Ok(opened))).is_err() {
                return;
            }
            service
        }
        Err(error) => {
            // Without a receiver nobody waits for this either.
            let _ = replies.send(Reply::Opened(Err(error)));
            return;
        }
    };
    while let Ok(request) = requests.recv() {
        if replies.send(answer(service.as_mut(), request)).is_err() {
            return;
        }
    }
}

fn answer(service: &mut dyn LocalService, request: Request) -> Reply {
    match request {
        Request::Summary { thread } => {
            Reply::Summary(service.summary(thread.as_ref().map(|name| name.as_str())))
        }
        Request::Models => Reply::Models(service.models()),
        Request::Threads => Reply::Threads(service.threads()),
        Request::Conversation { thread, shown } => {
            Reply::Conversation(conversation(service, &thread, shown))
        }
        Request::Spaces => Reply::Spaces(service.spaces()),
        Request::Records { space } => Reply::Records(service.records(&space)),
        Request::Record { space, fact } => Reply::Record(service.record(&space, &fact)),
        Request::ReviewChange(change) => {
            let review = service.review_change(&change);
            Reply::Reviewed(change, review)
        }
        Request::Apply(change, review) => Reply::Applied(service.apply_change(change, review)),
        Request::Prepare(question) => Reply::Prepared(service.prepare(question).map(Box::new)),
        Request::Confirm(review) => Reply::Confirmed(service.confirm(*review)),
    }
}

fn conversation(
    service: &mut dyn LocalService,
    thread: &str,
    shown: usize,
) -> Result<Conversation, LocalError> {
    let mut turns = service.history(thread)?;
    // Everything from the oldest loaded answer on, with the unanswered
    // questions in between.
    let older = turns
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, turn)| turn.answered)
        .nth(shown.saturating_sub(1))
        .map_or(0, |(at, _)| at);
    let rows = turns
        .drain(older..)
        .map(|turn| {
            let body = if turn.answered {
                match service.turn(&turn.id) {
                    Ok(text) if text.id == turn.id => Body::Text(text),
                    // A refused text stays visible as a refused row.
                    _ => Body::Unreadable,
                }
            } else {
                Body::Unanswered
            };
            Row { turn, body }
        })
        .collect();
    Ok(Conversation { rows, older })
}
