#![forbid(unsafe_code)]

use std::pin::Pin;
use std::task;

#[derive(Debug)]
pub struct ReplyStream<T>(Source<T>);

#[derive(Debug)]
enum Source<T> {
    Grpc(tonic::Streaming<T>),
    Scripted(std::vec::IntoIter<Result<T, tonic::Status>>),
}

impl<T> ReplyStream<T> {
    pub fn scripted(items: Vec<Result<T, tonic::Status>>) -> Self {
        Self(Source::Scripted(items.into_iter()))
    }

    pub async fn message(&mut self) -> Result<Option<T>, tonic::Status> {
        match &mut self.0 {
            Source::Grpc(stream) => stream.message().await,
            Source::Scripted(items) => items.next().transpose(),
        }
    }
}

impl<T> From<tonic::Streaming<T>> for ReplyStream<T> {
    fn from(stream: tonic::Streaming<T>) -> Self {
        Self(Source::Grpc(stream))
    }
}

impl<T> Unpin for ReplyStream<T> {}

impl<T> tonic::codegen::tokio_stream::Stream for ReplyStream<T> {
    type Item = Result<T, tonic::Status>;

    fn poll_next(
        self: Pin<&mut Self>,
        context: &mut task::Context<'_>,
    ) -> task::Poll<Option<Self::Item>> {
        match &mut self.get_mut().0 {
            Source::Grpc(stream) => Pin::new(stream).poll_next(context),
            Source::Scripted(items) => task::Poll::Ready(items.next()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReplyStream;

    #[tokio::test]
    async fn a_scripted_stream_gives_its_items_then_its_end() {
        let mut stream = ReplyStream::scripted(vec![Ok(1_u8), Err(tonic::Status::aborted("cut"))]);

        assert_eq!(stream.message().await.ok(), Some(Some(1)));
        assert_eq!(
            stream.message().await.err().map(|status| status.code()),
            Some(tonic::Code::Aborted)
        );
        assert_eq!(stream.message().await.ok(), Some(None));
    }
}
