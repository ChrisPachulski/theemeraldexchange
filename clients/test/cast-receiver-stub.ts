// A stand-in for Google's Web Receiver SDK, served in place of the gstatic
// URL. Enough of cast.framework for the real receiver page to start, take a
// LOAD, talk on the custom namespace and report media status. It plays
// nothing: tests move the clock through window.__castStub.
export const RECEIVER_SDK_URL = 'https://www.gstatic.com/cast/sdk/libs/caf_receiver/v3/cast_receiver_framework.js'

export const RECEIVER_SDK_STUB = `
(function () {
  var state = {
    interceptors: {}, started: null, listeners: {}, custom: {}, sent: [], stopped: 0, time: 0, duration: 0,
    audio: [], activeAudio: null, text: [], activeText: [], canDisplay: true, edits: 0,
    onSend: null, onStop: null
  };
  function manager(kind) {
    return {
      getTracks: function () { return state[kind]; },
      getActiveId: function () { return state.activeAudio; },
      getActiveIds: function () { return state.activeText; },
      getTracksByLanguage: function (l) { return state[kind].filter(function (t) { return t.language === l; }); },
      setActiveByLanguage: function (l) {
        var t = this.getTracksByLanguage(l)[0];
        if (kind === 'audio') state.activeAudio = t.trackId; else state.activeText = [t.trackId];
      }
    };
  }
  var playerManager = {
    setMessageInterceptor: function (t, f) { state.interceptors[t] = f; },
    addEventListener: function (t, f) { state.listeners[t] = f; },
    getAudioTracksManager: function () { return manager('audio'); },
    getTextTracksManager: function () { return manager('text'); },
    getCurrentTimeSec: function () { return state.time; },
    getDurationSec: function () { return state.duration; },
    stop: function () { state.stopped += 1; if (state.onStop) state.onStop(); }
  };
  var context = {
    getPlayerManager: function () { return playerManager; },
    canDisplayType: function () { return state.canDisplay; },
    getDeviceCapabilities: function () { return { is_hdr_supported: false }; },
    sendCustomMessage: function (ns, id, m) { state.sent.push(m); if (state.onSend) state.onSend(ns, id, m); },
    addCustomMessageListener: function (ns, f) { state.custom[ns] = f; },
    addEventListener: function (t, f) { state.listeners[t] = f; },
    start: function (o) { state.started = o; }
  };
  function Track(id, type) { this.trackId = id; this.type = type; }
  function ErrorData(type) { this.type = type; }
  window.__castStub = state;
  window.cast = { framework: {
    CastReceiverContext: { getInstance: function () { return context; } },
    CastReceiverOptions: function () {}, PlaybackConfig: function () {},
    events: { EventType: { PLAYER_LOAD_COMPLETE: 'PLAYER_LOAD_COMPLETE', MEDIA_FINISHED: 'MEDIA_FINISHED', REQUEST_STOP: 'REQUEST_STOP' } },
    system: { EventType: { SHUTDOWN: 'SHUTDOWN' }, MessageType: { JSON: 'JSON' } },
    messages: {
      MessageType: { LOAD: 'LOAD', MEDIA_STATUS: 'MEDIA_STATUS' }, StreamType: { BUFFERED: 'BUFFERED', LIVE: 'LIVE' },
      HlsSegmentFormat: { FMP4: 'fmp4', TS: 'ts' }, HlsVideoSegmentFormat: { FMP4: 'fmp4', MPEG2_TS: 'mpeg2_ts' },
      TrackType: { TEXT: 'TEXT' }, TextTrackType: { SUBTITLES: 'SUBTITLES' },
      ErrorType: { LOAD_FAILED: 'LOAD_FAILED' }, ErrorReason: { INVALID_REQUEST: 'INVALID_REQUEST' },
      EndedReason: { INTERRUPTED: 'INTERRUPTED', END_OF_STREAM: 'END_OF_STREAM' },
      Command: { ALL_BASIC_MEDIA: 12303, EDIT_TRACKS: 4096 },
      Track: Track, ErrorData: ErrorData
    }
  } };
})();`
