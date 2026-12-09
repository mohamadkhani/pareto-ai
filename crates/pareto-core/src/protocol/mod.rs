//! Inbound wire-protocol adapters.
//!
//! A protocol module translates a client's wire format to and from the
//! gateway's internal OpenAI-shaped request and response. It holds no
//! database, routing, upstream, settlement, or HTTP-handler code: a host calls
//! it around [`crate::chat::execute`].
//!
//! Today only the Anthropic Messages API is adapted (D77); the outbound
//! provider wire stays OpenAI.

pub mod anthropic;
