use crate::downloader::DownloadCandidate;
use crate::models::VideoInfo;

pub fn build_download_candidates(
    ordered_opts: &[(String, String)],
    info: &VideoInfo,
) -> Vec<DownloadCandidate> {
    let collect_with_backups = |primary: &str| {
        let mut out = vec![primary.to_string()];
        for bu in info.audio_backups_of(primary).into_iter().chain(info.backups_of(primary)) {
            if !out.contains(&bu) {
                out.push(bu);
            }
        }
        out
    };
    ordered_opts
        .iter()
        .map(|(_, u)| {
            let mut v_urls = vec![u.clone()];
            v_urls.extend(info.backups_of(u));
            let a_urls = info
                .audio_map
                .get(u)
                .map(|au| collect_with_backups(au))
                .unwrap_or_default();
            let audio_upgrade_urls = if a_urls.is_empty() {
                info.audio_upgrade_map
                    .get(u)
                    .filter(|up| up.as_str() != u.as_str())
                    .map(|up| collect_with_backups(up))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            DownloadCandidate {
                video_urls: v_urls,
                audio_urls: a_urls,
                audio_upgrade_urls,
            }
        })
        .collect()
}
