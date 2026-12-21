//! Notifications on macOS, written like the Windows ones (`tauri_winrt_notification::Toast`), so
//! `notify` says everything once. Notification Center talks to the app through its window's event
//! loop: the window takes the toasts from `taken` and shows them.

use std::{convert::Infallible, path::Path, sync::Arc};

use parking_lot::Mutex;
use tokio::sync::mpsc;

type Activated = Arc<dyn Fn(Option<String>) -> Result<(), Infallible> + Send + Sync>;

#[derive(Clone)]
pub struct Toast {
    pub title: String,
    pub text: String,
    /// Label and id.
    pub buttons: Vec<(String, String)>,
    activated: Option<Activated>,
}

pub enum IconCrop {
    Square,
}

pub enum Duration {
    Long,
}

static WINDOW: Mutex<Option<mpsc::UnboundedSender<Toast>>> = Mutex::new(None);

/// What is to be shown from now on, for the window.
pub fn taken() -> mpsc::UnboundedReceiver<Toast> {
    let (tx, rx) = mpsc::unbounded_channel();
    *WINDOW.lock() = Some(tx);
    rx
}

impl Toast {
    pub fn new(_app: &str) -> Self {
        Self {
            title: String::new(),
            text: String::new(),
            buttons: Vec::new(),
            activated: None,
        }
    }

    pub fn title(mut self, title: &str) -> Self {
        self.title = title.to_owned();
        self
    }

    pub fn text1(mut self, text: &str) -> Self {
        self.text = text.to_owned();
        self
    }

    /// macOS shows the app's own icon.
    pub fn icon(self, _: &Path, _: IconCrop, _: &str) -> Self {
        self
    }

    /// How long one stays is the user's choice in System Settings.
    pub fn duration(self, _: Duration) -> Self {
        self
    }

    pub fn add_button(mut self, label: &str, id: &str) -> Self {
        self.buttons.push((label.to_owned(), id.to_owned()));
        self
    }

    pub fn on_activated(
        mut self,
        f: impl Fn(Option<String>) -> Result<(), Infallible> + Send + Sync + 'static,
    ) -> Self {
        self.activated = Some(Arc::new(f));
        self
    }

    /// The user pressed the button with this id, or the notification itself (None).
    pub fn activate(&self, button: Option<String>) {
        if let Some(f) = &self.activated {
            let Ok(()) = f(button);
        }
    }

    pub fn show(self) -> Result<(), &'static str> {
        match &*WINDOW.lock() {
            Some(window) => window.send(self).map_err(|_| "the window is closed"),
            None => Err("there is no window"),
        }
    }
}
