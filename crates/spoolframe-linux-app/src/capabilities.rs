//! What this client says it plays, as the SDK's device tells the server
//! (P1-07, PGPU-06): what the chosen engine decodes, and what the screen
//! shows. Only the engine chosen is asked, never the union of every
//! engine's: the server plans for the one that will play.

use spoolframe_types::{ClientCapabilities, DisplayCapabilities};

use crate::playback_backend::Engine;

/// What `engine` plays here, on a screen showing HDR as `show_hdr` says.
/// Call after the engine's [`Engine::init`].
pub fn capabilities(engine: Engine, show_hdr: bool) -> ClientCapabilities {
    ClientCapabilities::from_decoders(engine.decoders(), &display(show_hdr))
}

/// What the screen shows, said connecting and with each playback
/// (PGPU-06), so a change to Show HDR applies at the next play: HDR10 and
/// HLG (the frames carry their colour state to GTK, and the compositor
/// maps them per monitor), or none of it, so the server tone-maps every
/// HDR film to SDR. Never Dolby Vision: claiming it has a profile 5 film
/// copied as it is, in Dolby's own colours until its RPU is applied,
/// which GTK does not do; the server converts it to HDR10 instead.
pub fn display(show_hdr: bool) -> DisplayCapabilities {
    DisplayCapabilities::for_hdr(show_hdr, false)
}
