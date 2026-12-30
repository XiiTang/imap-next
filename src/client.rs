use std::fmt::{Debug, Formatter};

use imap_codec::{
    imap_types::{
        auth::AuthenticateData,
        command::Command,
        response::{CommandContinuationRequest, Data, Greeting, Response, Status},
        secret::Secret,
    },
    AuthenticateDataCodec, CommandCodec, GreetingCodec, IdleDoneCodec, ResponseCodec,
};
use thiserror::Error;

use crate::{
    client_send::{ClientSendEvent, ClientSendState, ClientSendTermination, SendBuffer},
    handle::{Handle, HandleGenerator, HandleGeneratorGenerator, RawHandle},
    receive::{ReceiveError, ReceiveEvent, ReceiveState},
    types::CommandAuthenticate,
    Interrupt, Io, State,
};

pub use crate::client_send::PreparedCommand;

/// Opaque, exactly encoded authentication response or IDLE terminator.
pub struct PreparedContinuation(Vec<u8>);

impl PreparedContinuation {
    /// The complete native line, including its framing.
    pub fn length(&self) -> usize {
        self.0.len()
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "return the native event directly without another allocation"
)]
pub enum Staged {
    Event(Event),
    Output(usize),
    BufferTooSmall,
}

static HANDLE_GENERATOR_GENERATOR: HandleGeneratorGenerator<CommandHandle> =
    HandleGeneratorGenerator::new();

#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Options {
    pub crlf_relaxed: bool,

    /// Max response size that can be parsed by the client.
    ///
    /// Bigger responses raise an error.
    pub max_response_size: u32,

    /// Forces the client not to handle greetings.
    ///
    /// If `true`, the next expected message is directly set to
    /// `NextExpectedMessage::Response`. This is particularly useful
    /// when greetings are processed outside of the [`Client`] scope
    /// (e.g. custom STARTTLS).
    pub discard_greeting: bool,
}

#[allow(clippy::derivable_impls)]
impl Default for Options {
    fn default() -> Self {
        Self {
            // Lean towards conformity
            crlf_relaxed: false,
            // We use a value larger than the default `server::Options::max_command_size`
            // because we assume that a client has usually less resource constraints than the
            // server.
            max_response_size: 100 * 1024 * 1024,
            // Process greetings by default
            discard_greeting: false,
        }
    }
}

pub struct Client {
    handle_generator: HandleGenerator<CommandHandle>,
    send_state: ClientSendState,
    receive_state: ReceiveState,
    next_expected_message: NextExpectedMessage,
}

impl Client {
    pub fn new(options: Options) -> Self {
        let send_state = ClientSendState::new(
            CommandCodec::default(),
            AuthenticateDataCodec::default(),
            IdleDoneCodec::default(),
        );

        let receive_state =
            ReceiveState::new(options.crlf_relaxed, Some(options.max_response_size));
        let next_expected_message = if options.discard_greeting {
            NextExpectedMessage::Response(ResponseCodec::default())
        } else {
            NextExpectedMessage::Greeting(GreetingCodec::default())
        };

        Self {
            handle_generator: HANDLE_GENERATOR_GENERATOR.generate(),
            send_state,
            receive_state,
            next_expected_message,
        }
    }

    /// Enqueues the [`Command`] for being sent to the client.
    ///
    /// The [`Command`] is not sent immediately but during one of the next calls of
    /// [`Client::next`]. All [`Command`]s are sent in the same order they have been
    /// enqueued.
    pub fn enqueue_command(&mut self, command: Command<'static>) -> CommandHandle {
        let prepared = self.prepare_command(command);
        self.enqueue_prepared(prepared)
    }

    /// Prepare the exact tagged command with its native encoder.
    pub fn prepare_command(&self, command: Command<'static>) -> PreparedCommand {
        self.send_state.prepare_command(command)
    }

    pub fn enqueue_prepared(&mut self, prepared: PreparedCommand) -> CommandHandle {
        let handle = self.handle_generator.generate();
        self.send_state.enqueue_prepared(handle, prepared);
        handle
    }

    fn progress_send(&mut self, buffer: &mut SendBuffer<'_>) -> Option<Event> {
        if let NextExpectedMessage::Greeting(_) = &self.next_expected_message {
            return None;
        }
        self.send_state.next(buffer).map(|event| match event {
            ClientSendEvent::Command { handle, command } => Event::CommandSent { handle, command },
            ClientSendEvent::Authenticate { handle } => Event::AuthenticateStarted { handle },
            ClientSendEvent::Idle { handle } => Event::IdleCommandSent { handle },
            ClientSendEvent::IdleDone { handle } => Event::IdleDoneSent { handle },
        })
    }

    fn progress(&mut self, buffer: &mut SendBuffer<'_>) -> Result<Staged, Interrupt<Error>> {
        loop {
            if let Some(event) = self.progress_send(buffer) {
                return Ok(Staged::Event(event));
            }
            let length = buffer.len();
            if length > 0 {
                if matches!(buffer, SendBuffer::Borrowed { bytes, .. } if length > bytes.len()) {
                    return Ok(Staged::BufferTooSmall);
                }
                return Ok(Staged::Output(length));
            }
            if let Some(event) = self.progress_receive()? {
                return Ok(Staged::Event(event));
            }
        }
    }

    /// Fill one supplied stage synchronously, or continue to receive while
    /// the previous stage still owns the caller's backing.
    pub fn next_staged(&mut self, bytes: Option<&mut [u8]>) -> Result<Staged, Interrupt<Error>> {
        match bytes {
            Some(bytes) => self.progress(&mut SendBuffer::Borrowed { bytes, length: 0 }),
            None => self.progress(&mut SendBuffer::Unavailable),
        }
    }

    fn progress_receive(&mut self) -> Result<Option<Event>, Interrupt<Error>> {
        let event = loop {
            match &self.next_expected_message {
                NextExpectedMessage::Greeting(codec) => {
                    match self.receive_state.next::<GreetingCodec>(codec) {
                        Ok(ReceiveEvent::DecodingSuccess(greeting)) => {
                            self.next_expected_message =
                                NextExpectedMessage::Response(ResponseCodec::default());
                            break Some(Event::GreetingReceived { greeting });
                        }
                        Ok(ReceiveEvent::LiteralAnnouncement { .. }) => {
                            // Unexpected literal, let's continue and see what happens
                            continue;
                        }
                        Err(interrupt) => return Err(handle_receive_interrupt(interrupt)),
                    }
                }
                NextExpectedMessage::Response(codec) => {
                    let response = match self.receive_state.next::<ResponseCodec>(codec) {
                        Ok(ReceiveEvent::DecodingSuccess(response)) => response,
                        Ok(ReceiveEvent::LiteralAnnouncement { .. }) => {
                            // The client must accept the literal in any case.
                            continue;
                        }
                        Err(Interrupt::Error(ReceiveError::DecodingFailure {
                            recoverable: true,
                            ..
                        })) if self.receive_state.message_bytes().starts_with(b"* ") => {
                            self.receive_state.accept_unread();
                            break Some(Event::UnreadResponse);
                        }
                        Err(interrupt) => return Err(handle_receive_interrupt(interrupt)),
                    };

                    match response {
                        Response::Status(status) => {
                            let event = if let Some(finish_result) =
                                self.send_state.maybe_terminate(&status)
                            {
                                match finish_result {
                                    ClientSendTermination::LiteralRejected { handle, command } => {
                                        Event::CommandRejected {
                                            handle,
                                            command,
                                            status,
                                        }
                                    }
                                    ClientSendTermination::AuthenticateAccepted {
                                        handle,
                                        command_authenticate,
                                    }
                                    | ClientSendTermination::AuthenticateRejected {
                                        handle,
                                        command_authenticate,
                                    } => Event::AuthenticateStatusReceived {
                                        handle,
                                        command_authenticate,
                                        status,
                                    },
                                    ClientSendTermination::IdleRejected { handle } => {
                                        Event::IdleRejected { handle, status }
                                    }
                                }
                            } else {
                                Event::StatusReceived { status }
                            };

                            break Some(event);
                        }
                        Response::Data(data) => break Some(Event::DataReceived { data }),
                        Response::CommandContinuationRequest(continuation_request) => {
                            if self.send_state.literal_continue() {
                                // We received a continuation request that was necessary for
                                // sending a command. So we abort receiving responses for now
                                // and continue with sending commands.
                                break None;
                            } else if let Some(handle) = self.send_state.authenticate_continue() {
                                break Some(Event::AuthenticateContinuationRequestReceived {
                                    handle,
                                    continuation_request,
                                });
                            } else if let Some(handle) = self.send_state.idle_continue() {
                                break Some(Event::IdleAccepted {
                                    handle,
                                    continuation_request,
                                });
                            } else {
                                break Some(Event::ContinuationRequestReceived {
                                    continuation_request,
                                });
                            }
                        }
                    }
                }
            }
        };

        Ok(event)
    }

    /// Exact bytes of the last received message. Read before progressing again.
    /// Authentication replies may contain secrets; callers must keep them private.
    pub fn received_message_bytes(&self) -> &[u8] {
        self.receive_state.message_bytes()
    }

    /// Consumed complete-message bytes since the previous call. Includes literal
    /// continuations handled internally, so external IO accounting remains exact.
    /// Detach bytes belonging to a security layer enabled after the last response.
    pub fn take_unparsed_after_message(&mut self) -> Option<Vec<u8>> {
        self.receive_state.take_unparsed_after_message()
    }

    pub fn take_consumed_input(&mut self) -> usize {
        self.receive_state.take_consumed_input()
    }

    pub fn set_authenticate_data(
        &mut self,
        authenticate_data: AuthenticateData<'static>,
    ) -> Result<CommandHandle, AuthenticateData<'static>> {
        self.send_state.set_authenticate_data(authenticate_data)
    }

    pub fn prepare_authenticate_data(&self, data: &AuthenticateData<'_>) -> PreparedContinuation {
        PreparedContinuation(self.send_state.prepare_authenticate_data(data))
    }

    pub fn enqueue_authenticate_data(
        &mut self,
        prepared: PreparedContinuation,
    ) -> Option<CommandHandle> {
        self.send_state.set_prepared_authenticate_data(prepared.0)
    }

    pub fn prepare_idle_done(&self) -> PreparedContinuation {
        PreparedContinuation(self.send_state.prepare_idle_done())
    }

    pub fn enqueue_idle_done(&mut self, prepared: PreparedContinuation) -> Option<CommandHandle> {
        self.send_state.set_prepared_idle_done(prepared.0)
    }

    pub fn set_idle_done(&mut self) -> Option<CommandHandle> {
        self.send_state.set_idle_done()
    }
}

impl Debug for Client {
    fn fmt(&self, f: &mut Formatter) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("handle_generator", &self.handle_generator)
            .finish_non_exhaustive()
    }
}

impl State for Client {
    type Event = Event;
    type Error = Error;

    fn enqueue_input(&mut self, bytes: &[u8]) {
        self.receive_state.enqueue_input(bytes);
    }

    fn next(&mut self) -> Result<Self::Event, Interrupt<Self::Error>> {
        let mut buffer = SendBuffer::Owned(Vec::new());
        match self.progress(&mut buffer)? {
            Staged::Event(event) => Ok(event),
            Staged::Output(_) => {
                let SendBuffer::Owned(bytes) = buffer else {
                    unreachable!()
                };
                Err(Interrupt::Io(Io::Output(bytes)))
            }
            Staged::BufferTooSmall => unreachable!(),
        }
    }
}

fn handle_receive_interrupt(interrupt: Interrupt<ReceiveError>) -> Interrupt<Error> {
    match interrupt {
        Interrupt::Io(io) => Interrupt::Io(io),
        Interrupt::Error(ReceiveError::DecodingFailure {
            depth_limit: Some(maximum),
            discarded_bytes,
            ..
        }) => Interrupt::Error(Error::ResponseDepth {
            maximum,
            discarded_bytes,
        }),
        Interrupt::Error(ReceiveError::DecodingFailure {
            discarded_bytes, ..
        }) => Interrupt::Error(Error::MalformedMessage { discarded_bytes }),
        Interrupt::Error(ReceiveError::ExpectedCrlfGotLf { discarded_bytes }) => {
            Interrupt::Error(Error::ExpectedCrlfGotLf { discarded_bytes })
        }
        Interrupt::Error(ReceiveError::MessageIsPoisoned { .. }) => {
            // Unreachable because we don't poison messages
            unreachable!()
        }
        Interrupt::Error(ReceiveError::MessageTooLong { discarded_bytes }) => {
            Interrupt::Error(Error::ResponseTooLong { discarded_bytes })
        }
    }
}

/// Handle for enqueued [`Command`].
///
/// This handle can be used to track the sending progress. After a [`Command`] was enqueued via
/// [`Client::enqueue_command`] it is in the process of being sent until [`Client::next`] returns
/// a [`Event::CommandSent`] or [`Event::CommandRejected`] with the corresponding handle.
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub struct CommandHandle(RawHandle);

/// Debug representation hiding the raw handle.
impl Debug for CommandHandle {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CommandHandle")
            .field(&self.0.generator_id())
            .field(&self.0.handle_id())
            .finish()
    }
}

impl Handle for CommandHandle {
    fn from_raw(handle: RawHandle) -> Self {
        Self(handle)
    }
}

#[derive(Debug)]
pub enum Event {
    /// A complete untagged line rejected by the grammar. Its exact bytes
    /// remain available through Client::received_message_bytes.
    UnreadResponse,
    /// [`Greeting`] received.
    GreetingReceived { greeting: Greeting<'static> },
    /// [`Command`] sent completely.
    CommandSent {
        /// Handle to the enqueued [`Command`].
        handle: CommandHandle,
        /// Formerly enqueued [`Command`].
        command: Command<'static>,
    },
    /// [`Command`] rejected due to literal.
    CommandRejected {
        /// Handle to enqueued [`Command`].
        handle: CommandHandle,
        /// Formerly enqueued [`Command`].
        command: Command<'static>,
        /// [`Status`] sent by the server to reject the [`Command`].
        ///
        /// Note: [`Client`] already handled this [`Status`] but it might still have
        /// useful information that could be logged or displayed to the user
        /// (e.g. [`Code::Alert`](crate::imap_types::response::Code::Alert)).
        status: Status<'static>,
    },
    /// AUTHENTICATE sent.
    AuthenticateStarted { handle: CommandHandle },
    /// Server requests (more) authentication data.
    ///
    /// The client MUST call [`Client::set_authenticate_data`] next.
    ///
    /// Note: The client can also progress the authentication by sending [`AuthenticateData::Cancel`].
    /// However, it's up to the server to abort the authentication flow by sending a tagged status response.
    AuthenticateContinuationRequestReceived {
        /// Handle to the enqueued [`Command`].
        handle: CommandHandle,
        continuation_request: CommandContinuationRequest<'static>,
    },
    /// [`Status`] received to authenticate command.
    AuthenticateStatusReceived {
        handle: CommandHandle,
        command_authenticate: CommandAuthenticate,
        status: Status<'static>,
    },
    /// IDLE sent.
    IdleCommandSent { handle: CommandHandle },
    /// IDLE accepted by server. Entering IDLE state.
    IdleAccepted {
        handle: CommandHandle,
        continuation_request: CommandContinuationRequest<'static>,
    },
    /// IDLE rejected by server.
    IdleRejected {
        handle: CommandHandle,
        status: Status<'static>,
    },
    /// DONE sent. Exiting IDLE state.
    IdleDoneSent { handle: CommandHandle },
    /// Server [`Data`] received.
    DataReceived { data: Data<'static> },
    /// Server [`Status`] received.
    StatusReceived { status: Status<'static> },
    /// Server [`CommandContinuationRequest`] response received.
    ///
    /// Note: The received continuation request was not part of [`Client`] handling.
    ContinuationRequestReceived {
        continuation_request: CommandContinuationRequest<'static>,
    },
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("Expected `\\r\\n`, got `\\n`")]
    ExpectedCrlfGotLf { discarded_bytes: Secret<Box<[u8]>> },
    #[error("Received malformed message")]
    MalformedMessage { discarded_bytes: Secret<Box<[u8]>> },
    #[error("Response exceeded parser depth {maximum}")]
    ResponseDepth {
        maximum: usize,
        discarded_bytes: Secret<Box<[u8]>>,
    },
    #[error("Response is too long")]
    ResponseTooLong { discarded_bytes: Secret<Box<[u8]>> },
}

#[derive(Clone, Debug)]
enum NextExpectedMessage {
    Greeting(GreetingCodec),
    Response(ResponseCodec),
}

#[test]
fn depth_error_keeps_the_complete_response() {
    let mut client = Client::new(Options {
        discard_greeting: true,
        ..Options::default()
    });
    let line = format!("* THREAD {}(1){}\r\n", "(2 ".repeat(32), "(3))".repeat(32));
    client.enqueue_input(line.as_bytes());
    match client.next() {
        Err(Interrupt::Error(Error::ResponseDepth {
            maximum,
            discarded_bytes,
        })) => {
            assert_eq!(maximum, 32);
            assert_eq!(discarded_bytes.declassify().as_ref(), line.as_bytes());
        }
        _ => panic!("expected a response depth error"),
    }
}
