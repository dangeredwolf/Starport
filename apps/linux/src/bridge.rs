use async_trait::async_trait;
use starport_app::{Change, Host, Picked, Presence, Question, SecretAnswer, SecretQuestion};
use tokio::sync::{mpsc, oneshot};

/// Something for the main thread, which is the only one that may touch a window.
pub enum Message {
    Changed(Change),
    /// The question is taken back when nobody waits for the reply any more.
    Secret(SecretQuestion, oneshot::Sender<Option<SecretAnswer>>),
    Choose(Question, oneshot::Sender<Option<Picked>>),
    Presence(oneshot::Sender<Option<Presence>>),
}

/// Passes everything on to the main thread.
pub struct Bridge(mpsc::UnboundedSender<Message>);

impl Bridge {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Message>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (Self(sender), receiver)
    }

    async fn ask<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<Option<T>>) -> Message,
    ) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        self.0.send(message(reply)).ok()?;
        answer.await.ok().flatten()
    }
}

#[async_trait]
impl Host for Bridge {
    fn changed(&self, change: Change) {
        // Fails only while quitting.
        let _ = self.0.send(Message::Changed(change));
    }

    async fn secret(&self, question: SecretQuestion) -> Option<SecretAnswer> {
        self.ask(|reply| Message::Secret(question, reply)).await
    }

    async fn choose(&self, question: Question) -> Option<Picked> {
        self.ask(|reply| Message::Choose(question, reply)).await
    }

    async fn confirm_presence(&self) -> Presence {
        self.ask(Message::Presence).await.unwrap_or(Presence::Declined)
    }
}
