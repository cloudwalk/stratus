//! Traits, types, and re-exported proc macros for Stratus enum metadata.

/// Maps each variant of a tagged enum to the value of its `#[kind(...)]` attribute, implemented
/// by the `RegistrationKind` derive.
///
/// The `Kind` associated type is the path prefix shared by every tag value, so a tag like
/// `RegistrationKind::Sync(handler)` declares `Kind = RegistrationKind` while leaving the kind
/// type itself to the consumer.
pub trait HasRegistrationKind {
    type Kind;

    fn registration_kind(&self) -> Self::Kind;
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
