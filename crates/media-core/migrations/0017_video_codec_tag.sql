-- The main video stream's sample-entry / FourCC tag (ffprobe codec_tag_string:
-- "hev1", "hvc1", "avc1", or "[0][0][0][0]" when the container carries none).
-- HEVC in ISO-BMFF tagged hev1 (in-band parameter sets) plays audio-only with
-- no picture on AVPlayer/Safari, which accept only hvc1, so the direct-play
-- decision must see the tag and route hev1 to the transcoder's lossless
-- fMP4 copy-remux (which re-tags hvc1). NULL = not yet probed: rows scanned
-- before this column existed keep today's decision until the boot-time
-- backfill (codec_tags::backfill_video_codec_tags) re-probes them.
ALTER TABLE media_files ADD COLUMN video_codec_tag TEXT;
