//! Inbound Anthropic Messages API translation (D77).
//!
//! The module is deliberately HTTP-free: [`translate_request`] turns the
//! Anthropic body into the OpenAI-shaped [`crate::chat`] request,
//! [`render_message`] renders one non-streaming completion as a message
//! object, [`sse::Translator`] turns the OpenAI SSE frames into the Anthropic
//! event sequence, and [`error`] renders the Anthropic error envelope. Routing,
//! budget, breaker, settlement and logging stay in the chat pipeline.

mod error;
mod parse;
mod render;
pub mod sse;

pub use error::{envelope, error_type, error_type_for_code, message_with_code};
pub use parse::{TranslateError, Translation, translate_request};
pub use render::{RenderContext, RenderError, render_message};
pub use sse::{StreamContext, Translator, adapt_body};
