use super::*;

// A partial run is reusable only under the same flight, DJI task, folder and
// complete list. Page order can change between reads, so key files by name.
#[derive(Clone)]
pub(in crate::flight_report) struct PhotoResume {
    dir: PathBuf,
}
const RESUME_MS: i64 = 24 * 60 * 60 * 1000;

impl PhotoResume {
    pub(in crate::flight_report) fn new(
        root: &Path,
        mission: &Mission,
        task: &str,
        media: &Media,
    ) -> Result<Self, String> {
        let folder = media_folder_key(&media.url).ok_or("无法核对司空媒体目录")?;
        let mut files: Vec<_> = media.files.iter().collect();
        files.sort_unstable();
        if files.len() > 200 || files.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("司空照片清单重复或超限，已停止采集".into());
        }
        for name in &files {
            let t = photo_time(name)?;
            if t < mission.start_time.saturating_sub(300000)
                || t > mission.end_time.saturating_add(300000)
            {
                return Err("照片不属于本次飞行，已停止采集。".into());
            }
        }
        let identity = json!([
            key(mission),
            task,
            folder,
            media.folder,
            media.root_folder_id,
            files
        ]);
        let dir = root
            .join(".cache")
            .join("partial")
            .join(evidence::digest(identity.to_string().as_bytes()));
        Ok(Self { dir })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(evidence::digest(name.as_bytes()))
    }

    pub(in crate::flight_report) fn store(&self, photo: &Photo) -> Result<(), String> {
        fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let mut file = tempfile::NamedTempFile::new_in(&self.dir).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec(photo).map_err(|e| e.to_string())?;
        file.write_all(evidence::digest(&bytes).as_bytes())
            .and_then(|_| file.write_all(&bytes))
            .map_err(|e| e.to_string())?;
        file.persist(self.path(&photo.name))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn read(&self, name: &str, now: i64) -> Option<Photo> {
        let bytes = fs::read(self.path(name)).ok()?;
        let (hash, data) = bytes.split_at_checked(64)?;
        if hash != evidence::digest(data).as_bytes() {
            return None;
        }
        let photo: Photo = serde_json::from_slice(data).ok()?;
        if photo.name != name
            || now.saturating_sub(photo.presentation.as_ref()?.captured_at) > RESUME_MS
        {
            return None;
        }
        photo.validate_presentation(now, true).ok()?;
        Some(photo)
    }

    pub(in crate::flight_report) fn load(&self, media: &Media, now: i64) -> HashMap<String, Photo> {
        media
            .files
            .iter()
            .filter_map(|name| self.read(name, now).map(|photo| (name.clone(), photo)))
            .collect()
    }

    pub(in crate::flight_report) fn finish(&self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(in crate::flight_report) fn prune_partial(root: &Path) {
    let Ok(entries) = fs::read_dir(root.join(".cache").join("partial")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if id.len() == 64
            && id.bytes().all(|c| c.is_ascii_hexdigit())
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_millis() > RESUME_MS as u128)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::fixture;
    use super::*;

    #[test]
    fn partial_session_resumes_after_restart_and_promotes_only_a_complete_report() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut data = fixture();
        let now = Utc::now().timestamp_millis();
        let first = &mut data.photos[0];
        let p = first.presentation.as_mut().unwrap();
        p.annotation_count = 1;
        p.labels = vec!["最高温度: 72.1℃".into()];
        p.data_url = Some(first.data_url.clone());
        let base = PhotoResume::new(root, &data.mission, "task", &data.media).unwrap();
        base.store(first).unwrap();
        drop(base);
        assert!(photos(root, &data.mission, &data.media, now).is_none());
        data.media.files.reverse();
        data.media.url = data.media.url.replace("page=1&pid=1", "pid=1&page=2");
        let same = PhotoResume::new(root, &data.mission, "task", &data.media).unwrap();
        let mut reuse = same.load(&data.media, now);
        assert_eq!(reuse.len(), 1);
        let mut fetched = Vec::new();
        data.photos = data
            .media
            .files
            .iter()
            .map(|name| {
                reuse.remove(name).unwrap_or_else(|| {
                    fetched.push(name.clone());
                    data.photos
                        .iter()
                        .find(|photo| &photo.name == name)
                        .unwrap()
                        .clone()
                })
            })
            .collect();
        assert_eq!(fetched, vec![data.media.files[0].clone()]);
        assert_eq!(
            data.photos[1].presentation.as_ref().unwrap().labels,
            ["最高温度: 72.1℃"]
        );
        validate(&data, now).unwrap();
        store_photos(root, &data).unwrap();
        same.finish();
        assert!(!same.dir.exists());
        let full = photos(root, &data.mission, &data.media, now).unwrap();
        assert_eq!(full.len(), 2);
        assert_eq!(full[1].display_url(), data.photos[1].display_url());
    }

    #[test]
    fn partial_cache_does_not_cross_task_flight_folder_or_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let data = fixture();
        let now = Utc::now().timestamp_millis();
        let open = |mission: &Mission, task: &str, media: &Media| {
            PhotoResume::new(dir.path(), mission, task, media).unwrap()
        };
        let saved = open(&data.mission, "task", &data.media);
        saved.store(&data.photos[0]).unwrap();
        let mut changed = data.mission.clone();
        changed.end_time += 1;
        assert!(open(&changed, "task", &data.media)
            .load(&data.media, now)
            .is_empty());
        assert!(open(&data.mission, "other", &data.media)
            .load(&data.media, now)
            .is_empty());
        for change in 0..4 {
            let mut media = data.media.clone();
            match change {
                0 => media.url = media.url.replace("pid=1", "pid=2"),
                1 => media.folder.push('x'),
                2 => media.root_folder_id = Some(3),
                _ => {
                    media.files.pop();
                }
            }
            assert!(open(&data.mission, "task", &media)
                .load(&media, now)
                .is_empty());
        }
        let mut bad = data.media.clone();
        bad.files[1] = bad.files[0].clone();
        assert!(PhotoResume::new(dir.path(), &data.mission, "task", &bad).is_err());
        bad.files[1] = "DJI_20260923070121_0002_V.jpeg".into();
        assert!(PhotoResume::new(dir.path(), &data.mission, "task", &bad).is_err());
    }

    #[test]
    fn incomplete_tampered_or_expired_photos_are_never_reused() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = fixture();
        let now = Utc::now().timestamp_millis();
        let saved = PhotoResume::new(dir.path(), &data.mission, "task", &data.media).unwrap();
        for photo in &data.photos {
            saved.store(photo).unwrap();
        }
        assert_eq!(saved.load(&data.media, now).len(), 2);
        assert!(saved.load(&data.media, now + RESUME_MS + 1).is_empty());
        let path = saved.path(&data.photos[0].name);
        let mut bytes = fs::read(&path).unwrap();
        bytes[0] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(saved.load(&data.media, now).len(), 1);
        fs::write(&path, b"unfinished").unwrap();
        assert_eq!(saved.load(&data.media, now).len(), 1);
        data.photos[0]
            .presentation
            .as_mut()
            .unwrap()
            .annotation_count = 1;
        saved.store(&data.photos[0]).unwrap();
        assert_eq!(saved.load(&data.media, now).len(), 1);
        fs::copy(saved.path(&data.photos[1].name), &path).unwrap();
        assert_eq!(saved.load(&data.media, now).len(), 1);
    }
}
