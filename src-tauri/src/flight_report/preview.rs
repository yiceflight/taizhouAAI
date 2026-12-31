//! One report builder owns the full-resolution material. Only the summary and
//! explicitly requested preview images cross the WebView boundary.
use super::*;
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

const EXPIRED: &str = "本次报告资料已失效，请重新匹配资料。";
type Material = Arc<AsyncMutex<Collected>>;

#[derive(Default)]
pub struct ReportBuilder(Mutex<Option<Session>>);

enum Session {
    Reading(u32, oneshot::Sender<()>),
    Ready(u32, Material),
}

#[derive(Deserialize)]
pub struct PreviewRef {
    pub id: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    id: u32,
    mission: Mission,
    local_event_id: Option<String>,
    without_air_data: bool,
    point_count: usize,
    pm25_all_zero: bool,
    chart_warning: Option<&'static str>,
    folder: String,
    photos: Vec<String>,
}

impl ReportBuilder {
    pub(super) fn begin(&self, id: u32) -> Result<oneshot::Receiver<()>, String> {
        let mut slot = self.0.lock().unwrap();
        if matches!(*slot, Some(Session::Reading(..))) {
            return Err("另一份报告正在读取资料，请稍后重试。".into());
        }
        let (tx, rx) = oneshot::channel();
        *slot = Some(Session::Reading(id, tx));
        Ok(rx)
    }

    pub(super) fn finish(
        &self,
        id: u32,
        data: Collected,
        all_zero: bool,
    ) -> Result<Preview, String> {
        let mut slot = self.0.lock().unwrap();
        if !matches!(*slot, Some(Session::Reading(current, _)) if current == id) {
            return Err(EXPIRED.into());
        }
        let preview = Preview {
            id,
            mission: data.mission.clone(),
            local_event_id: data.local_event_id.clone(),
            without_air_data: data.without_air_data,
            point_count: data.air.points.len(),
            pm25_all_zero: all_zero,
            chart_warning: air_chart::archive_warning(&data.air),
            folder: data.media.folder.clone(),
            photos: data.media.files.clone(),
        };
        *slot = Some(Session::Ready(id, Arc::new(AsyncMutex::new(data))));
        Ok(preview)
    }

    pub(super) fn material(&self, id: u32) -> Result<Material, String> {
        match &*self.0.lock().unwrap() {
            Some(Session::Ready(current, data)) if *current == id => Ok(data.clone()),
            _ => Err(EXPIRED.into()),
        }
    }

    pub(super) fn discard(&self, id: u32) {
        let mut slot = self.0.lock().unwrap();
        if matches!(*slot, Some(Session::Reading(current, _) | Session::Ready(current, _)) if current == id)
        {
            if let Some(Session::Reading(_, tx)) = slot.take() {
                let _ = tx.send(());
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().take();
    }
}

#[tauri::command]
pub async fn discard_flight_report_preview(
    builder: tauri::State<'_, ReportBuilder>,
    id: u32,
) -> Result<(), String> {
    builder.discard(id);
    Ok(())
}

#[tauri::command]
pub async fn flight_report_preview_photo(
    app: tauri::AppHandle,
    builder: tauri::State<'_, ReportBuilder>,
    id: u32,
    index: usize,
) -> Result<String, String> {
    let access = crate::data_reset::access(&app)?;
    let material = builder.material(id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = {
            let data = material.blocking_lock();
            crate::data_reset::require_generation(*access, data.data_generation)?;
            data.photos
                .get(index)
                .ok_or(EXPIRED)?
                .decode_display_image()?
                .0
        };
        use image::ImageDecoder;
        let mut decoder = image::ImageReader::new(Cursor::new(&bytes))
            .with_guessed_format()
            .map_err(|e| e.to_string())?
            .into_decoder()
            .map_err(|e| e.to_string())?;
        let orientation = decoder.orientation().map_err(|e| e.to_string())?;
        let mut image = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
        image.apply_orientation(orientation);
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 88)
            .encode_image(&image.thumbnail(1280, 1280).to_rgb8())
            .map_err(|e| e.to_string())?;
        Ok(format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg)))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_scoped_and_late_results_cannot_replace_a_retry() {
        let builder = ReportBuilder::default();
        let mut cancelled = builder.begin(1).unwrap();
        assert!(builder.begin(2).is_err());
        builder.discard(1);
        assert!(cancelled.try_recv().is_ok());
        let _retry = builder.begin(2).unwrap();
        builder.discard(1);
        assert!(builder
            .finish(1, super::super::tests::sample(), false)
            .is_err());
        let mut data = super::super::tests::sample();
        let name = "thermal.jpeg";
        data.media.files.push(name.into());
        data.photos.push(Photo {
            name: name.into(),
            kind: "thermal".into(),
            data_url: "x".repeat(4_000_000),
            presentation: None,
        });
        let preview = builder.finish(2, data, true).unwrap();
        let json = serde_json::to_string(&preview).unwrap();
        assert!(json.len() < 1024 && json.contains(name) && json.contains("\"pm25AllZero\":true"));
        assert_eq!(
            builder.material(2).unwrap().blocking_lock().photos[0]
                .data_url
                .len(),
            4_000_000
        );
        assert!(builder.material(1).is_err());
        builder.clear();
        assert!(builder.material(2).is_err());
    }

    #[test]
    #[ignore = "requires a local archive, generates a temporary report only"]
    fn archived_material_round_trip() {
        let path = std::env::var("TAIZHOU_PREVIEW_SOURCE").unwrap();
        let data: Collected = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let builder = ReportBuilder::default();
        let _receiver = builder.begin(1).unwrap();
        let preview = builder.finish(1, data, false).unwrap();
        let payload = serde_json::to_vec(&preview).unwrap();
        let reference: PreviewRef = serde_json::from_slice(&payload).unwrap();
        let material = builder.material(reference.id).unwrap();
        let data = material.blocking_lock();
        let temp = tempfile::tempdir().unwrap();
        let output = persist_flight_report(temp.path(), &data, &[], false, false).unwrap();
        let size = fs::metadata(&output.summary.path).unwrap().len();
        assert!(size > 10000);
        assert_eq!(output.summary.photo_count, data.photos.len());
        let mut word = zip::ZipArchive::new(fs::File::open(&output.summary.path).unwrap()).unwrap();
        assert!(word.by_name("word/document.xml").unwrap().size() > 1000);
        println!(
            "{} photos, {} points, {} bytes preview, {} bytes docx",
            data.photos.len(),
            data.air.points.len(),
            payload.len(),
            size
        );
    }
}
