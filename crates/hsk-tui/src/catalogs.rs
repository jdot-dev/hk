//! Presentation metadata collected during refresh, never during rendering.
use hsk_sources::{HttpGet, SourceError};
use std::{collections::BTreeMap, sync::Mutex, time::Duration};

pub(crate) type Pricing = BTreeMap<String, BTreeMap<String, String>>;

/// Retain only advertised numeric price fields alongside the existing catalog request.
pub(crate) struct CatalogHttp<'a> {
    pub inner: &'a dyn HttpGet,
    pub pricing: Mutex<Pricing>,
}
impl HttpGet for CatalogHttp<'_> {
    fn get(
        &self,
        url: &str,
        bearer: Option<&str>,
        timeout: Duration,
    ) -> Result<Vec<u8>, SourceError> {
        let bytes = self.inner.get(url, bearer, timeout)?;
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            let mut pricing = self
                .pricing
                .lock()
                .map_err(|_| SourceError::FakeUnavailable)?;
            for model in value["data"].as_array().into_iter().flatten() {
                if let Some(id) = model["id"].as_str() {
                    let fields = model["pricing"]
                        .as_object()
                        .into_iter()
                        .flat_map(|p| p.iter())
                        .filter_map(|(key, value)| {
                            let number = value.as_f64().or_else(|| value.as_str()?.parse().ok())?;
                            number.is_finite().then(|| {
                                (
                                    key.clone(),
                                    value
                                        .as_str()
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| value.to_string()),
                                )
                            })
                        })
                        .collect();
                    // The local endpoint is fetched last and wins duplicate IDs.
                    pricing.insert(id.into(), fields);
                }
            }
        }
        Ok(bytes)
    }
}
