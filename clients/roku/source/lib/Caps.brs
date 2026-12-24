' Playback capabilities advertised to POST /api/media/playback/{kind}/{id}.
'
' Baseline (every Roku): HLS with MPEG-TS segments, H.264 video, stereo AAC.
'   containers  ["mp4"]   direct play only for MP4; the server refuses MKV
'                         progressive delivery anyway, so MKV titles arrive as
'                         a copy-remux or re-encode HLS session.
'   video       ["h264"]  + "hevc" only when the device says it decodes HEVC
'                         (direct-play MP4 only: hls_fmp4_hevc stays false so
'                         HLS is always H.264 in TS, the safe Roku baseline).
'   audio       ["aac"]   + "ac3"/"eac3" only when roDeviceInfo.CanDecodeAudio
'                         reports the connected sink handles them.
'   aac_max_channels 2    multichannel AAC is not universally decodable on
'                         Roku hardware; surround arrives as AC-3/E-AC-3.
'   hdr false             the transcoder tone-maps; HDR passthrough is unproven.
'   alt_audio             extra audio tracks as separate HLS renditions
'                         (#EXT-X-MEDIA), which is what feeds the audio picker.
' facts: { hevc, ac3, eac3, uhd, altAudio } booleans.
function EE_BuildCaps(facts as object) as object
    video = ["h264"]
    if facts.hevc = true then video.Push("hevc")
    audio = ["aac"]
    if facts.eac3 = true then audio.Push("eac3")
    if facts.ac3 = true then audio.Push("ac3")
    maxHeight = 1080
    if facts.uhd = true and facts.hevc = true then maxHeight = 2160
    return {
        containers: ["mp4"],
        video_codecs: video,
        max_height: maxHeight,
        hdr: false,
        audio_codecs: audio,
        aac_max_channels: 2,
        hls_fmp4_hevc: false,
        alt_audio: facts.altAudio = true
    }
end function
