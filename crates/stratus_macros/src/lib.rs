//! Traits, types, and re-exported proc macros for Stratus enum metadata.

/// How a JSON-RPC method is registered on the jsonrpsee `RpcModule`, declared per variant by the
/// `#[kind(...)]` attribute of the `RegistrationKind` derive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationKind {
    /// Registered with `RpcModule::register_method`; runs inline on the async runtime.
    Sync,
    /// Registered with `RpcModule::register_async_method`.
    Async,
    /// Registered with `RpcModule::register_blocking_method`; runs on the blocking pool.
    Blocking,
    /// Intercepted by the RPC middleware and dispatched to the dedicated blocking pool.
    Middleware,
    /// Registered with `RpcModule::reegister_subscription`
    Subscription,
}

/// Maps each variant of an RPC method enum to its [`RegistrationKind`], implemented by the
/// `RegistrationKind` derive from the `#[kind(...)]` attributes.
pub trait HasRegistrationKind {
    fn registration_kind(&self) -> RegistrationKind;
}

/// Numeric JSON-RPC error codes, implemented by the `ErrorCode` derive from the `#[error_code]`
/// attributes.
pub trait ErrorCode {
    fn error_code(&self) -> i32;
    fn str_repr_from_err_code(code: i32) -> Option<&'static str>;
}

pub use stratus_macros_impl::ErrorCode;
pub use stratus_macros_impl::FakeEnum;
pub use stratus_macros_impl::RegistrationKind;
