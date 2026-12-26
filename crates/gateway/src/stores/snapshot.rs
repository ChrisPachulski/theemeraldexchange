//! Keep the exact bytes (including legacy rows) and check the disk, even when
//! the service is happily serving a cached policy from before a disk failure.

use std::collections::BTreeMap;

use super::*;

pub(crate) type StoreImages = BTreeMap<&'static str, Vec<u8>>;

impl<T> JsonStore<T> {
    pub(super) fn decode(&self, bytes: &[u8]) -> Result<T, String> {
        let raw: Raw = serde_json::from_slice(bytes).map_err(|e| {
            format!(
                "[{}] cannot parse {} (corrupted?): {e}",
                self.label,
                self.path.display()
            )
        })?;
        if self.required.load(Ordering::Relaxed) && self.label == "userPolicies" {
            // Normalizing a damaged rating or filter would silently lift it.
            // Older section maps omit allowed sections, so fill those first.
            for policy in raw.values() {
                let mut checked = policy.clone();
                if let Some(section) = checked
                    .get_mut("allowedSections")
                    .and_then(Value::as_object_mut)
                {
                    for flag in ["live", "downloads", "arr"] {
                        section.entry(flag).or_insert(Value::Bool(true));
                    }
                }
                crate::routes::parse_policy(&checked).map_err(|reason| {
                    format!("invalid policy in {} ({reason})", self.path.display())
                })?;
            }
        }
        Ok((self.parse)(raw))
    }
}

impl<T: PartialEq> JsonStore<T> {
    async fn image(&self, cached: Option<&T>, initialize: bool) -> Result<Vec<u8>, String> {
        let fail = |e: std::io::Error| format!("read required {}: {e}", self.path.display());
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(e) if initialize && e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = self.path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(fail)?;
                }
                // create_new never overwrites an existing file or dangling link.
                write_private(&self.path, b"{}\n").await.map_err(fail)?;
                b"{}\n".to_vec()
            }
            Err(e) => return Err(fail(e)),
        };
        self.required.store(true, Ordering::Relaxed);
        let disk = self.decode(&bytes)?;
        if cached.is_some_and(|live| *live != disk) {
            return Err(format!(
                "{} changed outside the gateway",
                self.path.display()
            ));
        }
        Ok(bytes)
    }
}

impl Stores {
    /// Hold the four writers across the server.db snapshot so a policy change
    /// can't straddle it. A feedback transaction takes the read side before
    /// either of its store mutexes. Never hold these during a large media copy.
    pub(crate) async fn snapshot<T>(
        &self,
        initialize: bool,
        server: impl Future<Output = Result<T, String>>,
    ) -> Result<(T, StoreImages), String> {
        let _transactions = self.feedback_writes.write().await;
        let policies = self.policies.cell.lock().await;
        let feedback = self.feedback.cell.lock().await;
        let watchlist = self.watchlist.cell.lock().await;
        let rejections = self.rejections.cell.lock().await;
        let images = BTreeMap::from([
            (
                "user-policies.json",
                self.policies.image(policies.as_deref(), initialize).await?,
            ),
            (
                "user-feedback.json",
                self.feedback.image(feedback.as_deref(), initialize).await?,
            ),
            (
                "user-watchlist.json",
                self.watchlist
                    .image(watchlist.as_deref(), initialize)
                    .await?,
            ),
            (
                "rejections.json",
                self.rejections
                    .image(rejections.as_deref(), initialize)
                    .await?,
            ),
        ]);
        Ok((server.await?, images))
    }
}
