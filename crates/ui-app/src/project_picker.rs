use std::{future::Future, path::PathBuf, pin::Pin, rc::Rc};

pub type PickFolderFuture = Pin<Box<dyn Future<Output = Option<PathBuf>>>>;

#[derive(Clone)]
pub struct ProjectPicker(pub Rc<dyn Fn() -> PickFolderFuture>);

impl ProjectPicker {
    pub fn native() -> Self {
        Self(Rc::new(|| Box::pin(pick_native_folder())))
    }

    pub async fn pick_folder(&self) -> Option<PathBuf> {
        (self.0)().await
    }
}

#[cfg(feature = "desktop")]
async fn pick_native_folder() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .pick_folder()
        .await
        .map(|handle| handle.path().to_path_buf())
}

#[cfg(not(feature = "desktop"))]
async fn pick_native_folder() -> Option<PathBuf> {
    None
}
