//! The playlist a player can safely retain across a stream-copy restart.

use super::{plan_damage_cut, segment_index};
use std::io;

/// A dying muxer writes ENDLIST along with a potentially damaged tail. While
/// the supervisor is deciding whether this is a real end, announce only the
/// prefix a repair would keep. A clean exit releases the entire playlist.
/// A still-growing EVENT playlist is served unchanged and immediately.
pub(super) fn copy_view(
    text: String,
    first: u64,
    fetched: Option<u64>,
    announced: &mut Option<u64>,
) -> io::Result<Vec<u8>> {
    let safe = if text.contains("#EXT-X-ENDLIST") {
        plan_damage_cut(&text, first, fetched.max(*announced))
            .playlist
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::WouldBlock, "waiting for copy to finish")
            })?
    } else {
        text
    };
    let last = safe
        .lines()
        .rev()
        .find_map(|line| segment_index(line.trim()));
    *announced = (*announced).max(last);
    Ok(safe.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unconfirmed_short_end_does_not_publish_the_segment_the_repair_will_replace() {
        let dying = "#EXTM3U\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\nseg_00000.ts\n\
                     #EXTINF:0.5,\nseg_00001.ts\n#EXT-X-ENDLIST\n";
        let mut last = None;
        let early = copy_view(dying.into(), 0, None, &mut last).unwrap_err();
        assert_eq!(early.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(last, None);
        // The viewer previously received the first segment in a growing list.
        let prefix = dying.split_once("#EXTINF:0.5").unwrap().0;
        assert_eq!(
            copy_view(prefix.into(), 0, None, &mut last).unwrap(),
            prefix.as_bytes()
        );
        assert_eq!(last, Some(0));
        assert_eq!(
            copy_view(dying.into(), 0, None, &mut last).unwrap(),
            prefix.as_bytes()
        );
        // The resumed writer now adds a discontinuity before segment 1.
        let resumed = format!("{prefix}#EXT-X-DISCONTINUITY\n#EXTINF:2,\nseg_00001.ts\n");
        assert_eq!(
            copy_view(resumed.clone(), 1, None, &mut last).unwrap(),
            resumed.as_bytes()
        );
        assert_eq!(last, Some(1));
    }
}
