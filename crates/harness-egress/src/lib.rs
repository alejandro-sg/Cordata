//! `harness-egress` (L3): the box-local, allow-only egress proxy (harness RFC R0b; H-09, R-03, R-07, R-09).
//!
//! * [`Egress::handle_connect`] / [`Egress::serve_tcp`]: HTTP `CONNECT` pass-through for `claude` and `agy`. The tunnel
//!   is opaque: nothing is read, terminated, altered or injected on it. Host, port and decision are logged.
//! * [`Egress::handle_http`] / [`Egress::serve_uds`]: plain HTTP over a Unix socket for native workers. A worker holds
//!   a placeholder; for the one configured host the proxy swaps in the real credential (from a `CredentialSource`),
//!   opens the upstream connection itself and scrubs the credential from anything echoed back.
//! * Every target is checked by the H-09 matcher, then the proxy resolves it itself and refuses the connection if
//!   any resolved address is loopback, link-local, private, unspecified or a metadata address.
//! * A configuration that does not load means no proxy (`Egress::new` returns the error).
//!
//! Not here yet: the production TLS connector for the swap path (an [`UpstreamTls`] implementation). Without one the
//! swap path refuses with 502 rather than send a credential in the clear.

mod config;
mod echo;
mod http;
mod proxy;

pub use config::{ConfigError, EgressConfig, SwapRule};
pub use proxy::{BoxFuture, ConnectLog, Egress, Resolver, Stream, SystemResolver, UpstreamTls};
