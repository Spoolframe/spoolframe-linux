//! GstPlay's commands, run in the order sent on a thread of their own,
//! never on the GTK main thread.
//!
//! Some of them set playbin3 properties that playsink answers under its
//! own lock: the text and visualization flags (GstPlay's
//! `set_subtitle_track_enabled` and `set_visualization_enabled` set them
//! too), the volume, the mute and the visualizer. While playsink sets its
//! video chain up, a streaming thread holds that lock and changes
//! gtk4paintablesink's state, which waits for the main thread. A main
//! thread setting such a property then waits for the lock, and neither
//! goes on (seen hung under Clapper, in a gdb dump of the two threads).
//!
//! So every command the backend sends GstPlay runs here, one after
//! another: those that only queue work on GstPlay's own thread (a load, a
//! play, a seek) too, so they keep their order with the flags around them
//! (subtitles off before the load that must open without them). The main
//! thread only reads GstPlay's own records, under GstPlay's lock, and
//! never waits for this thread.

use std::sync::mpsc;

/// One command, for the GstPlay it is run with.
pub(super) type Command = Box<dyn FnOnce(&gst_play::Play) + Send>;

/// The thread GstPlay's commands run on; it ends once its sender goes and
/// the commands sent before have run, and the GstPlay it holds goes with
/// it.
pub(super) struct Commands {
    send: Option<mpsc::Sender<Command>>,
}

impl Commands {
    pub fn start(play: gst_play::Play) -> std::io::Result<Self> {
        let (send, receive) = mpsc::channel::<Command>();
        std::thread::Builder::new()
            .name("spoolframe-gst-commands".into())
            .spawn(move || {
                for command in receive {
                    command(&play);
                }
                // The last reference, often: GstPlay's dispose joins its
                // thread, here and not on the main thread.
                drop(play);
            })?;
        Ok(Self { send: Some(send) })
    }

    /// Runs `command` after those sent before it.
    pub fn run(&self, command: impl FnOnce(&gst_play::Play) + Send + 'static) {
        let sent = self
            .send
            .as_ref()
            .is_some_and(|send| send.send(Box::new(command)).is_ok());
        if !sent {
            tracing::warn!("a GstPlay command after its thread ended");
        }
    }

    /// No more commands: the thread ends once those sent have run.
    pub fn finish(&mut self) {
        self.send.take();
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        self.finish();
    }
}
