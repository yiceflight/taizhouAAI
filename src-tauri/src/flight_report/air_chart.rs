use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AirChart {
    #[serde(default)]
    pub map: Option<AirMap>,
    pub method: String,
    pub source_channel: String,
    pub mission_id: u64,
    pub start_time: i64,
    pub end_time: i64,
    pub point_count: usize,
    pub maximum: f64,
    pub minimum: f64,
    pub captured_at: i64,
    pub width: i64,
    pub height: i64,
    pub data_url: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AirMap {
    pub method: String,
    pub mission_id: u64,
    pub source_channel: String,
    pub captured_at: i64,
    pub width: i64,
    pub height: i64,
    pub original_width: i64,
    pub original_height: i64,
    pub crop: MapCrop,
    pub padding_ratio: f64,
    pub legend_labels: Vec<String>,
    #[serde(default)] // A fresh capture carries only the original.
    pub data_url: String,
    pub original_data_url: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct MapCrop { pub x: i64, pub y: i64, pub width: i64, pub height: i64 }

pub(super) const PM25_MAP_METHOD: &str = "airins-pm25-card-export-v2";
const VERIFIED_NO_CANVAS: &str = "airins-verified-no-canvas";

impl AirChart {
    pub(super) fn missing_canvas(&self) -> bool {
        self.method == VERIFIED_NO_CANVAS
    }
}

pub(super) fn archive_warning(air: &AirData) -> Option<&'static str> {
    air.chart.as_ref().filter(|c| c.missing_canvas()).map(|_|
        "可飞 PM2.5 曲线画布未加载，未归档曲线截图。报告保留采样数据和轨迹图。")
}

impl AirMap {
    fn verify_pm25_capture(&self, mission_id: u64) -> Result<(), String> {
        if self.method != PM25_MAP_METHOD || self.source_channel != "ad_9" || self.mission_id != mission_id {
            return Err("可飞轨迹图缺少本航次的 PM2.5 图层核验，请重新采集。".into());
        }
        Ok(())
    }
}

fn map_png(url: &str, width: i64, height: i64, max_bytes: usize) -> Result<Vec<u8>, String> {
    if !(1..=10000).contains(&width) || !(1..=10000).contains(&height) || width * height > 20_000_000 {
        return Err("可飞浓度轨迹图尺寸无效".into());
    }
    let (bytes, ext) = decode_image_with_limit(url, max_bytes)?;
    if ext != "png" || image_dimensions(&bytes)? != (width, height) {
        return Err("可飞浓度轨迹图尺寸不匹配".into());
    }
    Ok(bytes)
}

pub(super) fn prepare_report_map(air: &mut AirData) -> Result<bool, String> {
    let Some(map) = air.chart.as_mut().and_then(|chart| chart.map.as_mut()) else {
        return if air.mission_id == 0 { Ok(false) } else { Err("未取得可飞 PM2.5 浓度轨迹图，请重新采集。".into()) };
    };
    map.verify_pm25_capture(air.mission_id)?;
    let from_original = map.data_url.is_empty();
    if from_original && (map.width, map.height) != (map.original_width, map.original_height) {
        return Err("可飞轨迹图原图尺寸不匹配".into());
    }
    let source = if from_original { &map.original_data_url } else { &map.data_url };
    let fits_report = source.len() <= "data:image/png;base64,".len() + IMAGE_MAX_BYTES / 3 * 4;
    if map.width <= i64::from(WORD_IMAGE_MAX_WIDTH) && fits_report {
        if from_original {
            map.data_url.clone_from(&map.original_data_url);
        }
        return Ok(from_original);
    }
    let bytes = map_png(source, map.width, map.height, ORIGINAL_MAP_MAX_BYTES)?;
    if map.width.min(map.height) < 200 {
        return Err("可飞浓度轨迹图尺寸无效".into());
    }
    let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .map_err(|e| format!("无法读取可飞浓度轨迹图：{e}"))?;
    // Preserve portrait detail at the report width. Only constrain height if the
    // resulting lossless PNG still exceeds the byte limit for Word media.
    let report_width = image.width().min(WORD_IMAGE_MAX_WIDTH);
    for max_height in [image.height(), image.height().min(WORD_IMAGE_MAX_WIDTH)] {
        let display = image.resize(report_width, max_height, image::imageops::FilterType::Lanczos3).into_rgba8();
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, display.width(), display.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header().and_then(|mut writer| writer.write_image_data(display.as_raw()))
            .map_err(|e| format!("无法缩小可飞浓度轨迹图：{e}"))?;
        if png.len() <= IMAGE_MAX_BYTES {
            map.data_url = format!("data:image/png;base64,{}", STANDARD.encode(png));
            map.width = display.width().into();
            map.height = display.height().into();
            return Ok(true);
        }
    }
    Err("可飞浓度轨迹图缩小后仍超过 12 MB".into())
}

pub fn validate(air: &AirData) -> Result<(), String> {
    let Some(chart) = &air.chart else { return Ok(()) };
    let values: Vec<_> = air.points.iter().filter_map(|p| p.pm25).collect();
    if chart.source_channel != "ad_9"
        || chart.mission_id != air.mission_id || chart.point_count != air.points.len()
        || Some(chart.start_time) != air.points.iter().map(|p| p.time).min()
        || Some(chart.end_time) != air.points.iter().map(|p| p.time).max()
        || values.is_empty() || chart.maximum != values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        || chart.minimum != values.iter().copied().fold(f64::INFINITY, f64::min)
        || chart.captured_at < chart.end_time
    { return Err("可飞 PM2.5 截图与本航次采样不匹配".into()); }
    if chart.missing_canvas() {
        if chart.map.is_none() || !chart.data_url.is_empty() || (chart.width, chart.height) != (0, 0) {
            return Err("可飞曲线缺失标记与轨迹图或截图资料不一致".into());
        }
    } else if chart.method != "airins-page-screenshot" || !(500..=10000).contains(&chart.width)
        || !(150..=10000).contains(&chart.height) || chart.width * chart.height > 20000000
        || image_dimensions(&decode_image(&chart.data_url)?.0)? != (chart.width, chart.height) {
        return Err("可飞 PM2.5 截图格式或尺寸不匹配".into());
    }
    if let Some(map) = &chart.map {
        map.verify_pm25_capture(air.mission_id)?;
        if map.captured_at < chart.end_time || map.padding_ratio != 0.1 || map.legend_labels.len() != 2
            || map.legend_labels.iter().any(|s| s.parse::<f64>().ok().is_none_or(|n| !n.is_finite()))
            || map.crop.x != 0 || map.crop.y != 0 || map.crop.width != map.original_width || map.crop.height != map.original_height
        { return Err("可飞浓度轨迹图与航次或裁剪规则不匹配".into()); }
        if map.original_width.min(map.original_height) < 200 {
            return Err("可飞浓度轨迹图尺寸无效".into());
        }
        // Wide exports, earlier long-edge thumbnails and byte-limited tall
        // exports may have a short edge below 200 px after proportional resizing.
        if map.width.min(map.height) < 200 {
            let scale = f64::from(WORD_IMAGE_MAX_WIDTH) / map.crop.width.max(map.crop.height) as f64;
            if scale >= 1.0 || map.width != (map.crop.width as f64 * scale).round() as i64
                || map.height != (map.crop.height as f64 * scale).round() as i64 {
                return Err("可飞浓度轨迹图尺寸无效".into());
            }
        }
        map_png(&map.data_url, map.width, map.height, IMAGE_MAX_BYTES)?;
        map_png(&map.original_data_url, map.original_width, map.original_height, ORIGINAL_MAP_MAX_BYTES)?;
    }
    Ok(())
}

pub fn archive(air: &AirData, root: &Path) -> Result<(), String> {
    if let Some(chart) = &air.chart {
        if !chart.missing_canvas() {
            let (bytes, ext) = decode_image(&chart.data_url)?;
            fs::write(root.join(format!("airins-pm25-chart.{ext}")), bytes).map_err(|e| e.to_string())?;
        }
        if let Some(map) = &chart.map {
            fs::write(root.join("airins-pm25-map.png"), decode_image(&map.data_url)?.0).map_err(|e| e.to_string())?;
            fs::write(root.join("airins-pm25-map-original.png"),
                map_png(&map.original_data_url, map.original_width, map.original_height, ORIGINAL_MAP_MAX_BYTES)?)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Collected {
        let mut data = super::super::tests::sample();
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 900, 250);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&vec![100; 900 * 250 * 3]).unwrap();
        }
        data.air.chart = Some(AirChart {
            map: None,
            method: "airins-page-screenshot".into(), source_channel:"ad_9".into(), mission_id:1,
            start_time:data.air.points[0].time, end_time:data.air.points[1].time,
            point_count:2, maximum:65.0, minimum:31.0, captured_at:Utc::now().timestamp_millis(),
            width:900, height:250, data_url:format!("data:image/png;base64,{}", STANDARD.encode(bytes)),
        });
        data
    }
    #[test]
    fn chart_is_bound_to_samples_and_absent_in_photo_only_mode() {
        let data = sample(); validate(&data.air).unwrap();
        let mut changed = data.clone(); changed.air.chart.as_mut().unwrap().mission_id = 2;
        assert!(validate(&changed.air).is_err());
        changed = data.clone(); changed.air.points[0].time += 1; assert!(validate(&changed.air).is_err());
        changed = data.clone(); changed.air.chart.as_mut().unwrap().width += 1; assert!(validate(&changed.air).is_err());
        changed = data.clone(); changed.air.points[0].pm25 = Some(0.0); assert!(validate(&changed.air).is_err());
        changed = data; changed.without_air_data = true;
        assert!(super::super::validate(&changed, i64::MAX).is_err());
    }
    fn attach_exported_map(data: &mut Collected, original: &[u8]) {
        let chart = data.air.chart.as_mut().unwrap();
        let (width, height) = image_dimensions(original).unwrap();
        let url = format!("data:image/png;base64,{}", STANDARD.encode(original));
        chart.map = Some(AirMap {
            method: PM25_MAP_METHOD.into(), mission_id: chart.mission_id,
            source_channel: "ad_9".into(), captured_at: chart.captured_at,
            width, height, original_width: width, original_height: height,
            crop: MapCrop { x: 0, y: 0, width, height }, padding_ratio: 0.1,
            legend_labels: vec!["0".into(), "50".into()], data_url: url.clone(),
            original_data_url: url,
        });
    }

    #[test]
    fn missing_canvas_requires_valid_samples_and_map_and_is_not_reused() {
        let mut data = sample();
        let chart = data.air.chart.as_mut().unwrap();
        let original = decode_image(&chart.data_url).unwrap().0;
        chart.method = VERIFIED_NO_CANVAS.into();
        chart.width = 0;
        chart.height = 0;
        chart.data_url.clear();
        assert!(validate(&data.air).is_err());
        attach_exported_map(&mut data, &original);
        validate(&data.air).unwrap();
        let mut invalid = data.air.clone();
        invalid.chart.as_mut().unwrap().maximum += 1.0;
        assert!(validate(&invalid).is_err());
        invalid = data.air.clone();
        invalid.chart.as_mut().unwrap().map.as_mut().unwrap().mission_id += 1;
        assert!(validate(&invalid).is_err());
        invalid = data.air.clone();
        invalid.chart.as_mut().unwrap().method = "airins-page-screenshot".into();
        assert!(validate(&invalid).is_err());
        assert_archived_report(&data, &original, None);
    }

    fn assert_archived_report(data: &Collected, original: &[u8], qa_docx: Option<std::ffi::OsString>) {
        let root = tempfile::tempdir().unwrap();
        let png = super::super::tests::PNG;
        let saved = persist(root.path(), data, &[png.into(), png.into()], false).unwrap();
        let dir = Path::new(&saved.path).parent().unwrap();
        let mut zip = zip::ZipArchive::new(fs::File::open(&saved.path).unwrap()).unwrap();
        assert!(zip.by_name("word/media/airins-pm25-chart.png").is_err());
        let settings: Value = serde_json::from_slice(&fs::read(dir.join("report-settings.json")).unwrap()).unwrap();
        let chart_file = dir.join("airins-pm25-chart.png");
        if data.air.chart.as_ref().unwrap().missing_canvas() {
            assert!(!chart_file.exists());
            assert_eq!(settings["airinsChartIncluded"], false);
            assert!(saved.warning.contains("未归档曲线截图"));
            assert_eq!(settings["airinsChartWarning"], saved.warning);
            assert!(!saved.without_air_data && saved.point_count == 2);
            assert!(cache::air(root.path(), &data.mission, i64::MAX).is_none());
        } else {
            assert!(!fs::read(chart_file).unwrap().is_empty());
            assert_eq!(settings["airinsChartIncluded"], true);
        }
        let mut embedded = Vec::new();
        zip.by_name("word/media/airins-pm25-map.png").unwrap().read_to_end(&mut embedded).unwrap();
        let map = data.air.chart.as_ref().unwrap().map.as_ref().unwrap();
        assert_eq!(image_dimensions(&embedded).unwrap(), (map.width, map.height));
        assert!(embedded == fs::read(dir.join("airins-pm25-map.png")).unwrap());
        assert!(fs::read(dir.join("airins-pm25-map-original.png")).unwrap() == original);
        if let Some(path) = qa_docx { fs::copy(&saved.path, path).unwrap(); }
        let mut doc = String::new();
        zip.by_name("word/document.xml").unwrap().read_to_string(&mut doc).unwrap();
        assert!(doc.contains("最高值") && doc.contains("48.0"));
        let table = doc.rsplit_once("<w:tbl>").unwrap().1.split_once("</w:tbl>").unwrap().0;
        assert!(table.contains("监测时间") && table.contains("09-22 07:01:21") && table.contains("65.0"));
        assert!(doc.contains("图3　可飞平台PM₂.₅浓度轨迹图"));
        assert!(doc.find("可飞平台PM₂.₅浓度轨迹图").unwrap() < doc.rfind("<w:tbl>").unwrap());
    }

    #[test]
    fn screenshot_is_archived_and_map_is_included_in_report() {
        let mut data = sample();
        let original = match std::env::var_os("TAIZHOU_MAP_QA_IMAGE") {
            Some(path) => fs::read(path).unwrap(),
            None => decode_image(&data.air.chart.as_ref().unwrap().data_url).unwrap().0,
        };
        attach_exported_map(&mut data, &original);
        let (width, height) = image_dimensions(&original).unwrap();
        let resized = prepare_report_map(&mut data.air).unwrap();
        assert_eq!(resized, width > i64::from(WORD_IMAGE_MAX_WIDTH) || original.len() > IMAGE_MAX_BYTES);
        let map = data.air.chart.as_ref().unwrap().map.as_ref().unwrap();
        let max_width = width.min(i64::from(WORD_IMAGE_MAX_WIDTH));
        assert!(map.width == max_width || (map.width < max_width && map.height == i64::from(WORD_IMAGE_MAX_WIDTH)));
        assert!((map.width as f64 - map.height as f64 * width as f64 / height as f64).abs() <= 1.0
            || (map.height as f64 - map.width as f64 * height as f64 / width as f64).abs() <= 1.0);
        if !resized {
            assert_eq!(map.data_url, map.original_data_url);
        }
        let mut invalid = data.air.clone();
        invalid.chart.as_mut().unwrap().map.as_mut().unwrap().mission_id += 1;
        assert!(validate(&invalid).is_err());
        assert_archived_report(&data, &original, std::env::var_os("TAIZHOU_MAP_QA_DOCX"));
    }

    #[test]
    fn report_map_requires_a_complete_pm25_capture_for_the_current_mission() {
        let mut data = sample();
        assert!(prepare_report_map(&mut data.air).is_err());
        let png = decode_image(&data.air.chart.as_ref().unwrap().data_url).unwrap().0;
        attach_exported_map(&mut data, &png);
        let map = data.air.chart.as_mut().unwrap().map.as_mut().unwrap();
        map.source_channel = "ad_4".into();
        assert!(prepare_report_map(&mut data.air).is_err());
        assert!(validate(&data.air).is_err());
        let map = data.air.chart.as_mut().unwrap().map.as_mut().unwrap();
        map.source_channel = "ad_9".into();
        map.crop.width -= 1;
        assert!(validate(&data.air).is_err());
    }

    fn solid_png(width: u32, height: u32, compression: png::Compression) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(compression);
        encoder.write_header().unwrap().write_image_data(&vec![85; (width * height * 3) as usize]).unwrap();
        bytes
    }

    #[test]
    fn narrow_portrait_and_previous_long_edge_thumbnail_are_reused() {
        let original = solid_png(300, 3000, png::Compression::Fast);
        let mut data = sample();
        attach_exported_map(&mut data, &original);
        assert!(!prepare_report_map(&mut data.air).unwrap());
        validate(&data.air).unwrap();
        let thumb = solid_png(160, 1600, png::Compression::Fast);
        let url = format!("data:image/png;base64,{}", STANDARD.encode(thumb));
        let map = data.air.chart.as_mut().unwrap().map.as_mut().unwrap();
        map.data_url = url.clone();
        map.width = 160;
        map.height = 1600;
        assert!(!prepare_report_map(&mut data.air).unwrap());
        validate(&data.air).unwrap();
        assert_eq!(data.air.chart.as_ref().unwrap().map.as_ref().unwrap().data_url, url);
    }

    #[test]
    fn tall_png_that_cannot_fit_at_its_original_width_is_reduced_to_the_report_byte_limit() {
        // Random RGBA values keep the report encoder from meeting the byte
        // limit by recompression alone, even though the width is already small.
        let mut pixels = vec![0_u8; 1400 * 2200 * 4];
        let mut seed = 0xd9f13567_u32;
        for pixel in pixels.chunks_exact_mut(4) {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            pixel.copy_from_slice(&seed.to_le_bytes());
        }
        let mut original = Vec::new();
        let mut encoder = png::Encoder::new(&mut original, 1400, 2200);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::NoCompression);
        encoder.write_header().unwrap().write_image_data(&pixels).unwrap();
        assert!(original.len() > IMAGE_MAX_BYTES);
        let mut data = sample();
        attach_exported_map(&mut data, &original);
        assert!(prepare_report_map(&mut data.air).unwrap());
        validate(&data.air).unwrap();
        let map = data.air.chart.as_ref().unwrap().map.as_ref().unwrap();
        assert_eq!((map.width, map.height), (1018, 1600));
        assert!(decode_image(&map.data_url).unwrap().0.len() <= IMAGE_MAX_BYTES);
        assert!(!prepare_report_map(&mut data.air).unwrap());
    }

    #[test]
    fn oversized_export_produces_one_resized_report_copy_and_preserves_original() {
        let original = solid_png(3000, 3000, png::Compression::NoCompression);
        assert!(2 * 4 * original.len().div_ceil(3) > 66_000_000);
        let mut data = sample();
        attach_exported_map(&mut data, &original);
        let map = data.air.chart.as_mut().unwrap().map.as_mut().unwrap();
        let mut receipt = serde_json::to_value(&*map).unwrap();
        receipt.as_object_mut().unwrap().remove("dataUrl");
        *map = serde_json::from_value(receipt).unwrap();
        assert!(prepare_report_map(&mut data.air).unwrap());
        validate(&data.air).unwrap();
        let map = data.air.chart.as_ref().unwrap().map.as_ref().unwrap();
        assert_eq!((map.width, map.height), (1600, 1600));
        assert_eq!((map.original_width, map.original_height), (3000, 3000));
        assert!(decode_image(&map.original_data_url).is_err());
        let display = map.data_url.clone();
        assert!(decode_image(&display).unwrap().0.len() < original.len());

        assert!(!prepare_report_map(&mut data.air).unwrap());
        assert_eq!(data.air.chart.as_ref().unwrap().map.as_ref().unwrap().data_url, display);
        assert_archived_report(&data, &original, None);
    }
}
