//! Cooperative cancellation without a runtime dependency.
//!
//! Pass a reference to [`crate::unified::DecodeOptions::with_borrowed_stop`] or
//! [`crate::encoder::EncodeOptions::with_borrowed_stop`] to borrow job-local state.
//! Use [`StopCheck`] for shared, owned cancellation or the default no-op.
//!
//! # Layout and cost
//!
//! [`StopCheck`] is two pointer widths (`16` bytes on 64-bit targets;
//! niche-optimized `Option<Arc<dyn Fn>>`):
//!
//! - [`StopCheck::none()`] — zero allocations, `const`, `check()` is a single
//!   predicted branch returning `Ok(())`.
//! - [`StopCheck::new`] / [`StopCheck::from_flag`] / [`StopCheck::from_atomic`] —
//!   one `Arc` allocation at construction, clone-cheap thereafter (refcount bump).
//! - [`StopCheck::maybe`] / [`StopCheck::maybe_flag`] — skips the `Arc`
//!   allocation when `None` (pairs naturally with `may_stop().then(...)`).

use alloc::sync::Arc;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

/// A cooperative cancellation check for decoding and encoding.
///
/// Use a shared reference to a closure or a [`StopCheck`] with
/// [`crate::unified::DecodeOptions::with_borrowed_stop`] or
/// [`crate::encoder::EncodeOptions::with_borrowed_stop`]. The codec stores
/// the reference without allocating or requiring a `'static` callback.
/// `Sync` lets the codec move to another thread within the borrow's scope.
///
/// ```
/// use fax::unified::{decode_slice, DecodeOptions, Error, StopReason};
/// use std::sync::atomic::{AtomicBool, Ordering};
///
/// let cancelled = AtomicBool::new(false);
/// let check = || {
///     if cancelled.load(Ordering::Relaxed) { Err(StopReason::Cancelled) } else { Ok(()) }
/// };
/// let options = DecodeOptions::tiff_group4(8, 1).with_borrowed_stop(&check);
/// cancelled.store(true, Ordering::Relaxed);
/// let result = decode_slice(&[], options, |_| unreachable!());
/// assert!(matches!(result, Err(Error::Stopped(StopReason::Cancelled))));
/// ```
pub trait Stop: Sync {
    /// Return the reason to stop, or `Ok(())` to continue.
    fn check(&self) -> Result<(), StopReason>;

    /// Return false only if `check` can never fail. The decoder may then
    /// skip checks during input refills.
    fn may_stop(&self) -> bool {
        true
    }
}

impl<F: Fn() -> Result<(), StopReason> + Sync> Stop for F {
    #[inline]
    fn check(&self) -> Result<(), StopReason> {
        self()
    }
}

impl Stop for StopCheck {
    #[inline]
    fn check(&self) -> Result<(), StopReason> {
        StopCheck::check(self)
    }

    #[inline]
    fn may_stop(&self) -> bool {
        StopCheck::may_stop(self)
    }
}

// Erase the callback type before entering the codec. Keep the owned
// variant concrete so the default no-op path still inlines.
#[derive(Clone)]
pub(crate) enum StopSource<'a> {
    Owned(StopCheck),
    Borrowed(&'a dyn Stop),
}

impl StopSource<'_> {
    pub(crate) const fn none() -> Self {
        Self::Owned(StopCheck::none())
    }

    pub(crate) fn as_stop(&self) -> &dyn Stop {
        match self {
            Self::Owned(stop) => stop,
            Self::Borrowed(stop) => *stop,
        }
    }

    #[inline]
    pub(crate) fn check(&self) -> Result<(), StopReason> {
        match self {
            Self::Owned(stop) => stop.check(),
            Self::Borrowed(stop) => stop.check(),
        }
    }
}

impl fmt::Debug for StopSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Owned(stop) => stop.fmt(f),
            Self::Borrowed(_) => f.write_str("Borrowed(..)"),
        }
    }
}

/// Owned cooperative-cancellation check.
///
/// Clone-cheap (`Arc` refcount), storable (`'static`, no lifetime parameters),
/// and bridgeable from any cancellation source (`enough`, `Arc<AtomicBool>`,
/// `tokio_util::CancellationToken`, etc.) via a closure.
///
/// Pass by value to [`crate::unified::DecodeOptions::with_stop`] or by
/// reference to [`crate::unified::DecodeOptions::with_borrowed_stop`].
/// The same methods are available on [`crate::encoder::EncodeOptions`].
#[derive(Clone, Default)]
pub struct StopCheck {
    inner: Option<Arc<dyn Fn() -> Result<(), StopReason> + Send + Sync>>,
}

impl StopCheck {
    /// A `StopCheck` that never fires. No allocation, no runtime cost.
    ///
    /// This is the default value and is `const`:
    ///
    /// ```rust
    /// use fax::unified::StopCheck;
    ///
    /// const NONE: StopCheck = StopCheck::none();
    /// assert!(NONE.check().is_ok());
    /// assert!(!NONE.may_stop());
    /// ```
    #[inline]
    pub const fn none() -> Self {
        Self { inner: None }
    }

    /// Wrap a reason-aware closure.
    ///
    /// The closure returns `Ok(())` to keep going, or `Err(reason)` to stop.
    /// This matches `enough::Stop::check()` directly, so lossless bridging
    /// from `enough` is a single `move || token.check().map_err(...)`. Use
    /// [`StopCheck::from_flag`] or [`StopCheck::from_atomic`] for the common
    /// boolean-flag case.
    ///
    /// ```rust
    /// use fax::unified::{StopCheck, StopReason};
    ///
    /// let stop = StopCheck::new(|| Err(StopReason::TimedOut));
    /// assert_eq!(stop.check(), Err(StopReason::TimedOut));
    /// ```
    #[inline]
    pub fn new<F>(f: F) -> Self
    where
        F: Fn() -> Result<(), StopReason> + Send + Sync + 'static,
    {
        Self {
            inner: Some(Arc::new(f)),
        }
    }

    /// Wrap a bool-returning closure; fires with [`StopReason::Cancelled`]
    /// when it returns `true`.
    ///
    /// ```rust
    /// use fax::unified::{StopCheck, StopReason};
    ///
    /// let stop = StopCheck::from_flag(|| true);
    /// assert_eq!(stop.check(), Err(StopReason::Cancelled));
    /// ```
    #[inline]
    pub fn from_flag<F>(f: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        Self::new(move || {
            if f() {
                Err(StopReason::Cancelled)
            } else {
                Ok(())
            }
        })
    }

    /// Wrap an `Arc<AtomicBool>` — fires with [`StopReason::Cancelled`] when
    /// the flag is `true` (using `Ordering::Relaxed`).
    ///
    /// For `Acquire` ordering or a different [`StopReason`], use
    /// [`StopCheck::from_flag`] or [`StopCheck::new`].
    ///
    /// ```rust
    /// use std::sync::atomic::{AtomicBool, Ordering};
    /// use std::sync::Arc;
    /// use fax::unified::{StopCheck, StopReason};
    ///
    /// let flag = Arc::new(AtomicBool::new(false));
    /// let stop = StopCheck::from_atomic(flag.clone());
    ///
    /// assert!(stop.check().is_ok());
    /// flag.store(true, Ordering::Relaxed);
    /// assert_eq!(stop.check(), Err(StopReason::Cancelled));
    /// ```
    #[inline]
    pub fn from_atomic(flag: Arc<AtomicBool>) -> Self {
        Self::from_flag(move || flag.load(Ordering::Relaxed))
    }

    /// Like [`StopCheck::new`], but `None` collapses to [`StopCheck::none()`],
    /// skipping the `Arc` allocation entirely.
    ///
    /// Pairs naturally with `bool::then` to bridge from sources with a
    /// `may_stop()` check (such as `enough::StopToken`):
    ///
    /// ```rust,ignore
    /// StopCheck::maybe(token.may_stop().then(|| {
    ///     let t = token.clone();
    ///     move || t.check().map_err(map_reason)
    /// }))
    /// ```
    #[inline]
    pub fn maybe<F>(f: Option<F>) -> Self
    where
        F: Fn() -> Result<(), StopReason> + Send + Sync + 'static,
    {
        match f {
            Some(f) => Self::new(f),
            None => Self::none(),
        }
    }

    /// Like [`StopCheck::from_flag`], but `None` collapses to
    /// [`StopCheck::none()`].
    #[inline]
    pub fn maybe_flag<F>(f: Option<F>) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        match f {
            Some(f) => Self::from_flag(f),
            None => Self::none(),
        }
    }

    /// Returns `Err(reason)` if the check fires, `Ok(())` otherwise.
    #[inline]
    pub fn check(&self) -> Result<(), StopReason> {
        match &self.inner {
            Some(f) => f(),
            None => Ok(()),
        }
    }

    /// Returns `true` if this check could ever fire (`false` for
    /// [`StopCheck::none()`]).
    #[inline]
    pub fn may_stop(&self) -> bool {
        self.inner.is_some()
    }
}

impl fmt::Debug for StopCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StopCheck")
            .field("may_stop", &self.may_stop())
            .finish()
    }
}

/// Why an operation was stopped.
///
/// Matches the variants and semantics of `enough::StopReason` so error types
/// and bridges are trivially portable between the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StopReason {
    /// Operation was explicitly cancelled.
    Cancelled,
    /// Operation exceeded its deadline.
    TimedOut,
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("operation cancelled"),
            Self::TimedOut => f.write_str("operation timed out"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for StopReason {}
