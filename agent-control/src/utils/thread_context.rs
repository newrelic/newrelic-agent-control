//! Wrappers around spawned threads that carry a cancellation channel, providing graceful (timed) and
//! blocking stop semantics plus a collection extension to stop many threads at once.

use std::{
    fmt,
    thread::{JoinHandle, sleep},
    time::Duration,
};
use tracing::{debug, error, trace};

const GRACEFUL_STOP_RETRY: u16 = 10;
const GRACEFUL_STOP_RETRY_INTERVAL: Duration = Duration::from_millis(100);

use crate::{
    event::{
        cancellation::CancellationMessage,
        channel::{EventConsumer, EventPublisher, pub_sub},
    },
    utils::threads::spawn_named_thread,
};

/// A thread that has been configured with a name and callback but not yet spawned.
pub struct NotStartedThreadContext<F, T = ()>
where
    F: FnOnce(EventConsumer<CancellationMessage>) -> T + Send + 'static,
    T: Send + 'static,
{
    thread_name: String,
    callback: F,
}

impl<F, T> NotStartedThreadContext<F, T>
where
    F: FnOnce(EventConsumer<CancellationMessage>) -> T + Send + 'static,
    T: Send + 'static,
{
    /// Creates a not-yet-started thread context with the given name and callback.
    pub fn new<S: Into<String>>(thread_name: S, callback: F) -> Self {
        Self {
            thread_name: thread_name.into(),
            callback,
        }
    }

    /// Spawns the thread, wiring up a cancellation channel, and returns its [`StartedThreadContext`].
    pub fn start(self) -> StartedThreadContext<T> {
        let (stop_publisher, stop_consumer) = pub_sub::<CancellationMessage>();
        debug!("Starting {} thread", self.thread_name);

        StartedThreadContext::new(
            self.thread_name.clone(),
            stop_publisher,
            spawn_named_thread(&self.thread_name, move || (self.callback)(stop_consumer)),
        )
    }
}
/// A running thread, paired with a publisher for signaling it to stop and its join handle.
pub struct StartedThreadContext<T = ()>
where
    T: Send + 'static,
{
    thread_name: String,
    stop_publisher: EventPublisher<CancellationMessage>,
    join_handle: JoinHandle<T>,
}

/// Errors produced while signaling or joining a thread during stop.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ThreadContextStopperError {
    /// Failed to publish the stop signal to the thread.
    #[error("error sending stop signal to '{thread}' thread: {error}")]
    EventPublisherError {
        /// Name of the thread that could not be signaled.
        thread: String,
        /// Underlying publisher error message.
        error: String,
    },

    /// The thread panicked or could not be joined.
    #[error("error joining '{thread}' thread: {error}")]
    JoinError {
        /// Name of the thread that could not be joined.
        thread: String,
        /// Underlying join error message.
        error: String,
    },

    /// The thread did not finish within the graceful-stop timeout.
    #[error("timeout waiting for '{thread}' thread to finish")]
    StopTimeout {
        /// Name of the thread that timed out.
        thread: String,
    },
}

impl<T> StartedThreadContext<T>
where
    T: Send + 'static,
{
    /// Returns a new `StartedThreadContext`
    ///
    /// At this point the thread is running in the background.
    /// In general, the thread will run until a message is published to the `stop_publisher`.
    /// Therefore, to stop the thread a message is published through the `stop_publisher`.
    ///
    /// # Exceptions
    /// There are exceptions to this rule. Some threads don't use the mechanism of the `stop_publisher`.
    /// In those cases, the channel will still be created but not used inside the thread.
    pub fn new(
        thread_name: String,
        stop_publisher: EventPublisher<CancellationMessage>,
        join_handle: JoinHandle<T>,
    ) -> Self {
        Self {
            thread_name,
            stop_publisher,
            join_handle,
        }
    }

    /// Returns the thread name.
    pub fn thread_name(&self) -> &str {
        &self.thread_name
    }

    fn join_thread(self) -> Result<T, ThreadContextStopperError> {
        self.join_handle
            .join()
            .map_err(|err| ThreadContextStopperError::JoinError {
                thread: self.thread_name,
                error: err
                    .downcast_ref::<&str>()
                    .unwrap_or(&"Unknown error")
                    .to_string(),
            })
    }

    /// It sends a stop signal with the given reason and periodically checks if the thread has
    /// finished until it timeout defined by `GRACEFUL_STOP_RETRY` * `GRACEFUL_STOP_RETRY_INTERVAL`.
    pub fn stop(self, reason: CancellationMessage) -> Result<T, ThreadContextStopperError> {
        trace!(thread = self.thread_name, "Publishing {reason:?}");
        // Stop consumer could be disconnected if the thread has finished already.
        // Either the stop is full or disconnected that shouldn't prevent to join the thread.
        let _ = self.stop_publisher.try_publish(reason).inspect_err(|err| {
            debug!(thread = self.thread_name, "Publishing stop failed: {}", err)
        });
        for _ in 0..GRACEFUL_STOP_RETRY {
            if self.join_handle.is_finished() {
                trace!(thread = self.thread_name, "Finished, joining");
                return self.join_thread();
            }
            sleep(GRACEFUL_STOP_RETRY_INTERVAL);
        }

        Err(ThreadContextStopperError::StopTimeout {
            thread: self.thread_name,
        })
    }

    /// It sends the given cancellation message and waits until the thread handle is joined.
    pub(crate) fn cancel_blocking(
        self,
        message: CancellationMessage,
    ) -> Result<T, ThreadContextStopperError> {
        let thread_name = self.thread_name.to_owned();
        trace!(thread = thread_name, "Publishing {message:?}");
        // Stop consumer could be disconnected if the thread has finished already.
        // Either the stop is full or disconnected that shouldn't prevent to join the thread.
        let _ = self
            .stop_publisher
            .try_publish(message)
            .inspect_err(|err| debug!(thread = thread_name, "Publishing stop failed: {}", err));

        trace!(thread = thread_name, "Joining");

        self.join_thread()
            .inspect(|_| debug!("Thread {thread_name} stopped"))
            .inspect_err(|e| error!("Error stopping thread {thread_name}: {e}"))
    }
}

/// The errors of the threads of a collection that could not be stopped, one per failed thread.
#[derive(Debug, PartialEq)]
pub struct ThreadCollectionStopperError(Vec<ThreadContextStopperError>);

impl ThreadCollectionStopperError {
    /// Returns the error of each thread that could not be stopped, or `Ok` if there is none.
    pub fn from_errors(errors: Vec<ThreadContextStopperError>) -> Result<(), Self> {
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Self(errors))
        }
    }

    /// Returns the error of each thread that could not be stopped.
    pub fn errors(&self) -> &[ThreadContextStopperError] {
        &self.0
    }
}

impl fmt::Display for ThreadCollectionStopperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} thread(s) could not be stopped", self.0.len())?;
        self.0
            .iter()
            .enumerate()
            .try_for_each(|(i, error)| write!(f, "{} {error}", if i == 0 { ":" } else { ";" }))
    }
}

impl std::error::Error for ThreadCollectionStopperError {}

/// Extension trait for stopping a collection of [`StartedThreadContext`] instances.
pub trait ThreadCollectionStopperExt {
    /// Stops every thread in the collection for the given reason, returning the errors of all the
    /// threads that failed.
    fn stop(self, reason: CancellationMessage) -> Result<(), ThreadCollectionStopperError>;
}

// Blanket implementation for all structures convertible to iterators of started threads
// without a meaningful result type
impl<I> ThreadCollectionStopperExt for I
where
    I: IntoIterator<Item = StartedThreadContext>,
{
    fn stop(self, reason: CancellationMessage) -> Result<(), ThreadCollectionStopperError> {
        let errors = self
            .into_iter()
            .filter_map(|thread| thread.cancel_blocking(reason).err())
            .collect();

        ThreadCollectionStopperError::from_errors(errors)
    }
}

#[cfg(test)]
#[allow(missing_docs)]
pub mod tests {
    use std::thread::sleep;
    use std::time::Duration;

    use crate::event::{cancellation::CancellationMessage, channel::EventConsumer};
    use crate::utils::thread_context::ThreadContextStopperError;

    use super::{NotStartedThreadContext, StartedThreadContext, ThreadCollectionStopperExt};

    impl StartedThreadContext {
        pub fn is_thread_finished(&self) -> bool {
            self.join_handle.is_finished()
        }
    }

    impl<T: Send + 'static> StartedThreadContext<T> {
        /// It sends a stop signal and waits until the thread handle is joined.
        pub fn stop_blocking(self) -> Result<T, ThreadContextStopperError> {
            self.cancel_blocking(CancellationMessage::SubAgentRemoved)
        }
    }

    #[test]
    fn test_thread_context_start_stop_blocking() {
        let thread_name = "test-thread";
        let callback = |stop_consumer: EventConsumer<CancellationMessage>| loop {
            if stop_consumer.is_cancelled_with_timeout(Duration::default()) {
                break;
            }
        };

        let started_thread_context = NotStartedThreadContext::new(thread_name, callback).start();
        assert!(!started_thread_context.is_thread_finished());
        started_thread_context.stop_blocking().unwrap();

        let started_thread_context = NotStartedThreadContext::new(thread_name, callback).start();
        assert!(!started_thread_context.is_thread_finished());
        started_thread_context
            .stop(CancellationMessage::SubAgentRemoved)
            .unwrap();
    }

    #[test]
    fn test_thread_context_start_stop_blocking_on_finished_thread() {
        let thread_name = "test-thread";
        let callback = |_stop_consumer: EventConsumer<CancellationMessage>| {
            // only to point out that
            print!("this thread will finish after this and _stop_consummer be disconnected")
        };

        let started_thread_context = NotStartedThreadContext::new(thread_name, callback).start();
        // wait for the thread to finish
        sleep(Duration::from_millis(100));
        started_thread_context.stop_blocking().unwrap();

        let started_thread_context = NotStartedThreadContext::new(thread_name, callback).start();
        // wait for the thread to finish
        sleep(Duration::from_millis(100));
        started_thread_context
            .stop(CancellationMessage::SubAgentRemoved)
            .unwrap();
    }

    #[test]
    fn test_thread_context_joins_panic_thread() {
        let thread_name = "test-thread";
        let callback = |_stop_consumer: EventConsumer<CancellationMessage>| {
            panic!("#### EXPECTED PANIC!!! ####")
        };

        let started_thread_context = NotStartedThreadContext::new(thread_name, callback).start();
        // wait for the thread to panic
        sleep(Duration::from_millis(100));
        assert_eq!(
            started_thread_context
                .stop(CancellationMessage::SubAgentRemoved)
                .unwrap_err(),
            ThreadContextStopperError::JoinError {
                thread: thread_name.to_string(),
                error: "#### EXPECTED PANIC!!! ####".to_string()
            }
        );
    }

    #[test]
    fn test_collection_stop_reports_every_failure() {
        let panicking = |name: &str| {
            let callback =
                |_: EventConsumer<CancellationMessage>| panic!("#### EXPECTED PANIC!!! ####");
            NotStartedThreadContext::new(name, callback).start()
        };
        let healthy = NotStartedThreadContext::new(
            "healthy",
            |stop_consumer: EventConsumer<CancellationMessage>| {
                while !stop_consumer.is_cancelled() {
                    sleep(Duration::from_millis(10));
                }
            },
        )
        .start();
        let threads = vec![panicking("first"), healthy, panicking("second")];
        // wait for the threads to panic
        sleep(Duration::from_millis(100));

        let error = threads
            .stop(CancellationMessage::SubAgentRemoved)
            .unwrap_err();

        assert_eq!(error.errors().len(), 2);
        assert_eq!(
            error.to_string(),
            "2 thread(s) could not be stopped: error joining 'first' thread: #### EXPECTED PANIC!!! ####; error joining 'second' thread: #### EXPECTED PANIC!!! ####"
        );
    }

    #[test]
    fn test_fail_stop() {
        let thread_name = "test-thread";
        let never_ending_fn = |_: EventConsumer<CancellationMessage>| {
            sleep(Duration::from_secs(u64::MAX));
        };
        let started_thread_context =
            NotStartedThreadContext::new(thread_name, never_ending_fn).start();

        assert!(!started_thread_context.is_thread_finished());

        assert_eq!(
            started_thread_context
                .stop(CancellationMessage::SubAgentRemoved)
                .unwrap_err(),
            ThreadContextStopperError::StopTimeout {
                thread: thread_name.to_string()
            }
        );
    }
}
