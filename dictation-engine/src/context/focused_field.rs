#[cfg(all(feature = "correction", target_os = "linux"))]
mod imp {
    use std::sync::Arc;

    use correction_engine::FocusedTextReader;
    use tokio::sync::Mutex;
    use tracing::debug;

    const MAX_FOCUSED_CHARS: usize = 2000;

    #[derive(Default)]
    pub struct FocusedField {
        reader: Mutex<Option<Arc<FocusedTextReader>>>,
    }

    impl FocusedField {
        pub async fn around_caret(&self, pid: Option<u32>) -> Option<String> {
            let pid = pid?;
            let reader = self.reader().await?;
            let read = reader.read(pid, MAX_FOCUSED_CHARS).await;
            self.keep_or_reconnect(&reader, read).await
        }

        pub async fn before_caret(&self, pid: Option<u32>) -> Option<String> {
            let pid = pid?;
            let reader = self.reader().await?;
            let read = reader.read_before_caret(pid, MAX_FOCUSED_CHARS).await;
            self.keep_or_reconnect(&reader, read).await
        }

        async fn reader(&self) -> Option<Arc<FocusedTextReader>> {
            let mut slot = self.reader.lock().await;
            if slot.is_none() {
                match FocusedTextReader::connect().await {
                    Ok(reader) => *slot = Some(Arc::new(reader)),
                    Err(e) => debug!("context: accessibility bus unavailable: {}", e),
                }
            }
            slot.clone()
        }

        async fn keep_or_reconnect(
            &self,
            reader: &Arc<FocusedTextReader>,
            read: anyhow::Result<Option<String>>,
        ) -> Option<String> {
            match read {
                Ok(text) => text,
                Err(e) => {
                    debug!("context: focused field read failed, reconnecting next time: {}", e);
                    let mut slot = self.reader.lock().await;
                    if slot.as_ref().is_some_and(|current| Arc::ptr_eq(current, reader)) {
                        *slot = None;
                    }
                    None
                }
            }
        }
    }
}

#[cfg(not(all(feature = "correction", target_os = "linux")))]
mod imp {
    #[derive(Default)]
    pub struct FocusedField;

    impl FocusedField {
        pub async fn before_caret(&self, _pid: Option<u32>) -> Option<String> {
            None
        }
    }
}

pub use imp::FocusedField;
