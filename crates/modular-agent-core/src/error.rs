/// Errors that occur during module operations.
///
/// Errors are categorized into:
///
/// - **Configuration errors**: `InvalidConfig`, `UnknownConfig`, `NoConfig`
/// - **Value errors**: `InvalidValue`, `InvalidArrayValue`
/// - **Module management errors**: `ModuleNotFound`, `ModuleAlreadyExists`
/// - **Connection errors**: `ConnectionNotFound`, `ConnectionAlreadyExists`
/// - **I/O errors**: `IoError`, `SerializationError`, `JsonParseError`
/// - **Retryable / provider errors**: `RateLimited`, `Overloaded`, `Timeout`, `ContextOverflow`, `Cancelled`
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[cfg(feature = "structured-execution")]
    #[error("Execution has closed")]
    ExecutionClosed,
    #[cfg(feature = "structured-execution")]
    #[error("Execution contract: {0}")]
    ExecutionContract(String),
    #[cfg(feature = "structured-execution")]
    #[error("Stream has ended")]
    StreamClosed,
    #[cfg(feature = "structured-execution")]
    #[error("Stream delivery failed: {0}")]
    StreamDelivery(String),
    /// Invalid value in an array element.
    #[error("Invalid {0} value in array")]
    InvalidArrayValue(String),

    /// Module definition is invalid.
    #[error("{0}: Module definition \"{1}\" is invalid")]
    InvalidDefinition(String, String),

    /// Invalid port name.
    #[error("Invalid port: {0}")]
    InvalidPin(String),

    /// Invalid patch name.
    #[error("Invalid patch name: {0}")]
    InvalidPatchName(String),

    /// Invalid value for the expected type.
    #[error("Invalid {0} value")]
    InvalidValue(String),

    /// Module definition is missing a required field.
    #[error("{0}: Module definition \"{1}\" is missing")]
    MissingDefinition(String, String),

    /// Failed to rename a patch.
    #[error("Failed to rename patch: {0}")]
    RenamePatchFailed(String),

    /// Unknown module definition kind.
    #[error("Unknown module def kind: {0}")]
    UnknownDefKind(String),

    /// Unknown module definition name.
    #[error("Unknown module def name: {0}")]
    UnknownDefName(String),

    /// Module definition is not implemented.
    #[error("Module definition \"{0}\" is not implemented")]
    NotImplemented(String),

    /// A module with this ID already exists.
    #[error("Module {0} already exists")]
    ModuleAlreadyExists(String),

    /// Failed to create a module.
    #[error("Failed to create module {0}")]
    ModuleCreationFailed(String),

    /// Module with the specified ID was not found.
    #[error("Module {0} not found")]
    ModuleNotFound(String),

    /// A connection names a module that is not in the patch it is added to.
    #[error("Module {0} is not in the patch")]
    ModuleNotInPatch(String),

    /// Source module in a connection was not found.
    #[error("Source module {0} not found")]
    SourceModuleNotFound(String),

    /// Duplicate ID detected.
    #[error("Duplicate id: {0}")]
    DuplicateId(String),

    /// Connection source handle is empty.
    #[error("Source handle is empty")]
    EmptySourceHandle,

    /// Connection target handle is empty.
    #[error("Target handle is empty")]
    EmptyTargetHandle,

    /// A connection between these ports already exists.
    #[error("Connection already exists")]
    ConnectionAlreadyExists,

    /// Connection with the specified ID was not found.
    #[error("Connection {0} not found")]
    ConnectionNotFound(String),

    /// Patch with the specified name was not found.
    #[error("Patch {0} not found")]
    PatchNotFound(String),

    /// The patch has no frame with this id.
    #[error("Frame {0} not found")]
    FrameNotFound(String),

    /// The patch already has a frame with this id.
    #[error("Frame {0} already exists")]
    FrameAlreadyExists(String),

    /// The frame would be inside itself.
    #[error("Frame {0} would be inside itself")]
    FrameCycle(String),

    /// The frame has a parent, and a frame inside a frame is not supported.
    #[error("Frame {0} is inside another frame, which is not supported")]
    NestedFrame(String),

    /// A module of a shared type cannot be in a frame.
    #[error("A module of type \"{0}\" cannot be in a frame")]
    SharedModuleInFrame(String),

    /// A value sent into a frame names no instance of it: the frame reads a
    /// key at `path`, the value has none there, and its flow is in no
    /// instance of the frame.
    #[error("Frame {frame}: the value has no key at `{path}`")]
    FrameKeyMissing { frame: String, path: String },

    /// The connections leaving a port lead into more than one frame, where
    /// one instance is to be named for all of them.
    #[error("The connections from {0} lead into more than one frame")]
    AmbiguousFrame(String),

    /// The patch is not running, so no instance of it can be made.
    #[error("Patch {0} is not running")]
    PatchNotRunning(String),

    /// The patch already has as many instances as it can have
    /// ([`ModularAgent::set_max_instances`](crate::ModularAgent::set_max_instances)).
    #[error("The patch already has {0} instances")]
    TooManyInstances(usize),

    /// The patch has no instance with this id.
    #[error("Instance \"{0}\" not found")]
    InstanceNotFound(String),

    /// A patch with this name already exists.
    #[error("Patch name \"{0}\" already exists")]
    PatchNameExists(String),

    /// Module definition was not found.
    #[error("Module {0} definition not found")]
    ModuleDefinitionNotFound(String),

    /// Module message sender was not found.
    #[error("Module tx for {0} not found")]
    ModuleTxNotFound(String),

    /// Failed to send a message to a module.
    #[error("Failed to send message: {0}")]
    SendMessageFailed(String),

    /// Serialization or deserialization error.
    #[error("Failed to serialize/deserialize: {0}")]
    SerializationError(String),

    /// I/O error.
    #[error("IO error: {0}")]
    IoError(String),

    /// JSON parsing error.
    #[error("JSON parsing error: {0}")]
    JsonParseError(String),

    /// Invalid file extension (expected JSON).
    #[error("Invalid file extension: expected JSON")]
    InvalidFileExtension,

    /// File name is empty.
    #[error("Empty file name")]
    EmptyFileName,

    /// Failed to get file stem from path.
    #[error("Failed to get file stem from path")]
    FileSystemError,

    /// Invalid configuration value.
    #[error("Configuration error: {0}")]
    InvalidConfig(String),

    /// No configuration is available for this module.
    #[error("No configuration available")]
    NoConfig,

    /// Configuration key does not exist.
    #[error("Unknown configuration: {0}")]
    UnknownConfig(String),

    /// No global configuration is available.
    #[error("No global configuration available")]
    NoGlobalConfig,

    /// Port (pin) was not found.
    #[error("Pin not found: {0}")]
    PinNotFound(String),

    /// Request was rejected because the provider rate limit was exceeded.
    ///
    /// `retry_after` carries the provider's suggested wait duration when a
    /// `Retry-After` header is present.
    #[error("Rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after: Option<std::time::Duration>,
    },

    /// Provider is temporarily overloaded (e.g. HTTP 529).
    #[error("Provider overloaded: {0}")]
    Overloaded(String),

    /// Request did not complete within the allotted time.
    #[error("Request timed out: {0}")]
    Timeout(String),

    /// Request exceeded the model's context window.
    #[error("Context overflow: {0}")]
    ContextOverflow(String),

    /// A saved value exists but cannot be read back: its file is not JSON,
    /// or the value does not fit the type of the field any more. `address`
    /// is the [`SavedAddress`](crate::SavedAddress) of the value, as text.
    #[error("Saved value at {address} cannot be read: {message}")]
    SavedUnreadable { address: String, message: String },

    /// Operation was cancelled before completion.
    #[error("Cancelled")]
    Cancelled,

    /// [`ModularAgent::shutdown`](crate::ModularAgent::shutdown) did not
    /// finish within the given duration.
    #[error("Shutdown timed out after {0:?}")]
    ShutdownTimeout(std::time::Duration),

    /// Generic module error.
    #[error("Module error: {0}")]
    Other(String),
}

impl Error {
    /// Returns `true` for errors that are transient and may succeed on retry.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::Overloaded(_) | Self::Timeout(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_variants_are_retryable() {
        assert!(
            Error::RateLimited {
                message: "slow down".into(),
                retry_after: None,
            }
            .is_retryable()
        );
        assert!(Error::Overloaded("busy".into()).is_retryable());
        assert!(Error::Timeout("deadline exceeded".into()).is_retryable());
    }

    #[test]
    fn non_retryable_variants_are_not_retryable() {
        assert!(!Error::ContextOverflow("too long".into()).is_retryable());
        assert!(!Error::Cancelled.is_retryable());
        assert!(!Error::InvalidValue("bad".into()).is_retryable());
        assert!(!Error::IoError("disk full".into()).is_retryable());
    }
}
