/* global window, document, Response, URL, KeyboardEvent, Event, HTMLImageElement, Element, setTimeout */
// The Emerald Exchange TV demo: an in-page stand-in for the server.
//
// Loaded as the first script of the demo's index.html (scripts/build-tv-demo.mjs
// prepends `window.__EEX_DEMO_DATA__ = {...}` to it). Nothing here talks to a
// network: every /api/* fetch and XMLHttpRequest of the page is answered from
// sample data, artwork and video are static files next to index.html, and
// there is no service worker, no eval and no request to another host.
//
//   - It starts signed out: the pairing screen shows a code and "a member
//     approves it" by itself after about four seconds.
//   - An on-page remote drives it from the parent page:
//       frame.contentWindow.postMessage({ type: 'eex-key', key: 'ArrowUp' }, '*')
//     key: ArrowUp | ArrowDown | ArrowLeft | ArrowRight | Enter | Back
//     (also MediaPlayPause, ChannelUp, ChannelDown). Each becomes the keydown
//     a real remote would deliver.
//   - Storage may be unavailable (a sandboxed frame): an in-memory stand-in
//     is installed when it throws.
(function () {
  'use strict'

  var DATA = window.__EEX_DEMO_DATA__ || {}
  var here = function (path) {
    return new URL(path, document.baseURI).href
  }

  // ── storage that cannot throw ──────────────────────────────────────────
  function memoryStorage() {
    var map = {}
    return {
      getItem: function (k) { return Object.prototype.hasOwnProperty.call(map, k) ? map[k] : null },
      setItem: function (k, v) { map[k] = String(v) },
      removeItem: function (k) { delete map[k] },
      clear: function () { map = {} },
      key: function (i) { return Object.keys(map)[i] || null },
      get length() { return Object.keys(map).length },
    }
  }
  ;['localStorage', 'sessionStorage'].forEach(function (name) {
    var ok = false
    try {
      window[name].setItem('eex.demo.probe', '1')
      window[name].removeItem('eex.demo.probe')
      ok = true
    } catch (e) {
      ok = false
    }
    if (!ok) {
      try {
        Object.defineProperty(window, name, { value: memoryStorage(), configurable: true })
      } catch (e2) {
        /* the app's own try/catch covers the rest */
      }
    }
  })
  // Every visit starts at the pairing screen, in TV mode, on Home.
  try {
    window.localStorage.removeItem('eex.deviceToken')
    window.localStorage.removeItem('eex.tv.ime')
  } catch (e) {
    /* nothing stored */
  }

  // ── sample library (invented titles only) ──────────────────────────────
  var slug = function (s) {
    return s.toLowerCase().replace(/[^a-z0-9]+/g, '')
  }
  var poster = function (title) {
    // Shaped like a TMDB URL so the app routes it through its image endpoint;
    // the <img> hook below then points it at demo/art/<slug>.svg.
    return [{ coverType: 'poster', remoteUrl: 'https://image.tmdb.org/t/p/original/' + slug(title) + '.jpg' }]
  }
  var day = 86400000
  var added = function (i) {
    return new Date(Date.now() - (i + 1) * day).toISOString()
  }

  var MOVIES = (DATA.movies || []).map(function (title, i) {
    return {
      id: i + 1, tmdbId: 1000 + i, title: title, sortTitle: title.toLowerCase(), year: 2015 + (i % 10),
      added: added(i), images: poster(title), monitored: true, hasFile: true, status: 'released',
      certification: i % 3 === 0 ? 'PG' : 'PG-13', runtime: 96 + i * 3,
      overview: title + ' is an invented film in the demo library. Nothing here is a real title.',
      genres: [['Drama', 'Mystery', 'Adventure', 'Comedy'][i % 4]], qualityProfileId: 1, rootFolderPath: '/movies',
      sizeOnDisk: 4000000000,
    }
  })
  var SERIES = (DATA.shows || []).map(function (title, i) {
    return {
      id: i + 1, tvdbId: 5000 + i, tmdbId: 9000 + i, title: title, sortTitle: title.toLowerCase(), year: 2018 + (i % 7),
      status: i % 2 ? 'continuing' : 'ended', images: poster(title),
      overview: title + ' is an invented series in the demo library.',
      genres: [['Drama', 'Thriller', 'Comedy'][i % 3]],
      seasons: [{ seasonNumber: 1, monitored: true, statistics: { episodeCount: 4, totalEpisodeCount: 4, episodeFileCount: 4 } }],
      statistics: { seasonCount: 1, episodeCount: 4, totalEpisodeCount: 4, episodeFileCount: 4, sizeOnDisk: 0 },
      monitored: true, qualityProfileId: 1, rootFolderPath: '/tv', added: added(i),
    }
  })
  var MEDIA_SHOWS = SERIES.map(function (s) {
    return { id: 500 + s.id, tmdb_id: s.tmdbId, tvdb_id: s.tvdbId, title: s.title, year: s.year, added_at: s.added }
  })
  var MEDIA_MOVIES = MOVIES.map(function (m) {
    return { id: 700 + m.id, tmdb_id: m.tmdbId, title: m.title, year: m.year, added_at: m.added, file_id: 800 + m.id, duration_secs: 24 }
  })
  var EP_TITLES = ['The Tide Turns', 'Lanterns Out', 'A Borrowed Key', 'What the Harbor Keeps']
  var episodesOf = function (showId) {
    return EP_TITLES.map(function (title, n) {
      return { id: showId * 10 + n + 1, show_id: showId, season: 1, episode: n + 1, title: title, air_date: null, file_id: showId * 100 + n + 1 }
    })
  }
  var CHANNELS = (DATA.channels || []).map(function (name, i) {
    return {
      stream_id: 101 + i, num: 101 + i, name: name, stream_icon: null, epg_channel_id: name, category_id: 21,
      tv_archive: 0, tv_archive_duration: null,
    }
  })
  var PROGRAMMES = DATA.programmes || ['Programme']
  // A guide laid around "now": each channel's slots start at a different
  // offset so the grid is not a wall of aligned boxes.
  var programmesFor = function (channel, index) {
    var now = Date.now()
    var slot = 30 + (index % 3) * 15
    var start = -(20 + index * 7) % slot - slot
    var out = []
    for (var k = 0; k < 7; k++) {
      var from = start + k * slot
      out.push({
        channel_id: channel.name,
        start_utc: new Date(now + from * 60000).toISOString(),
        stop_utc: new Date(now + (from + slot) * 60000).toISOString(),
        title: PROGRAMMES[(index + k) % PROGRAMMES.length],
        description: PROGRAMMES[(index + k) % PROGRAMMES.length] + ' on ' + channel.name + '.',
      })
    }
    return out
  }
  var grid = function () {
    return CHANNELS.map(function (c, i) {
      var row = {}
      for (var k in c) row[k] = c[k]
      row.programmes = programmesFor(c, i)
      return row
    })
  }
  var nowOn = function (channel, index) {
    var t = Date.now()
    var list = programmesFor(channel, index)
    for (var i = 0; i < list.length; i++) {
      if (Date.parse(list[i].start_utc) <= t && t < Date.parse(list[i].stop_utc)) return list[i]
    }
    return list[0]
  }
  var ARTISTS = (DATA.artists || []).map(function (a, i) {
    return { id: i + 1, name: a.name, album_count: a.albums.length, albums: a.albums }
  })
  var ALBUMS = []
  var TRACKS = []
  ARTISTS.forEach(function (artist) {
    artist.albums.forEach(function (album) {
      var id = ALBUMS.length + 1
      ALBUMS.push({
        id: id, artist_id: artist.id, artist_name: artist.name, title: album.title, year: album.year,
        track_count: album.tracks.length, art_url: '/api/media/images/album/' + id,
      })
      album.tracks.forEach(function (title, n) {
        TRACKS.push({ id: id * 100 + n + 1, album_id: id, title: title, track_no: n + 1, duration_secs: 24 })
      })
    })
  })
  var USER = { sub: 'plex:1001', username: 'Demo', role: 'admin' }

  // ── the "server" ───────────────────────────────────────────────────────
  var PAIR_AFTER_MS = 4000
  var pairStartedAt = 0
  var TOKEN = 'demo-device-token'
  var MEDIA = {
    vod: here('demo/media/master.m3u8'),
    subs: here('demo/media/subs.vtt'),
  }
  var LIVE_SEGMENTS = (DATA.live && DATA.live.segments) || 0
  var LIVE_SEGMENT_SECS = (DATA.live && DATA.live.segmentSecs) || 2
  var liveEpoch = Date.now()

  /** A sliding live playlist that loops the packaged segments for ever. */
  function livePlaylist() {
    var n = LIVE_SEGMENTS
    var seq = Math.floor((Date.now() - liveEpoch) / (LIVE_SEGMENT_SECS * 1000))
    var lines = [
      '#EXTM3U', '#EXT-X-VERSION:7', '#EXT-X-TARGETDURATION:' + Math.ceil(LIVE_SEGMENT_SECS),
      '#EXT-X-MEDIA-SEQUENCE:' + seq, '#EXT-X-DISCONTINUITY-SEQUENCE:' + Math.floor(seq / n),
      '#EXT-X-MAP:URI="' + here('demo/media/live_init.mp4') + '"',
    ]
    for (var i = seq; i < seq + 4; i++) {
      if (i % n === 0 && i !== seq) lines.push('#EXT-X-DISCONTINUITY')
      lines.push('#EXTINF:' + LIVE_SEGMENT_SECS.toFixed(3) + ',')
      lines.push(here('demo/media/live_' + ('00' + (i % n)).slice(-3) + '.mp4'))
    }
    return lines.join('\n') + '\n'
  }

  var json = function (body, status) {
    return { status: status || 200, type: 'application/json', body: JSON.stringify(body) }
  }
  var has = function (hay, needle) {
    return hay.toLowerCase().indexOf(needle) >= 0
  }
  var byTerm = function (list, term, idKey) {
    var m = /^tmdb:(\d+)$/.exec(term)
    return list.filter(function (x) {
      return m ? x[idKey] === Number(m[1]) : has(x.title, term)
    })
  }
  var lookup = function (list, term, idKey) {
    return byTerm(list, term, idKey).map(function (x) {
      var copy = {}
      for (var k in x) if (k !== 'id') copy[k] = x[k]
      return copy
    })
  }

  /** One request in, one reply out. `req`: { method, url (URL), headers, body }. */
  function route(req) {
    var p = req.url.pathname
    var q = req.url.searchParams
    var method = req.method
    var signedIn = /^Bearer\s+\S/.test(req.headers.authorization || '')

    if (p === '/api/auth/device/link/start') {
      pairStartedAt = Date.now()
      return json({ code: 'EMRD2468', verify_url: 'https://your-server.example/#/link/EMRD2468', expires_in: 600, interval: 1 })
    }
    if (p === '/api/auth/device/link/poll') {
      if (!pairStartedAt || Date.now() - pairStartedAt < PAIR_AFTER_MS) return json({ status: 'pending' })
      return json({ status: 'authorized', token: TOKEN, server_id: 'demo', user: USER })
    }
    if (p === '/api/me') return signedIn ? json({ user: USER }) : json({}, 401)
    if (p === '/api/auth/methods') return json({ plex: false, apple: false, google: false, workos: false })
    if (p === '/api/telemetry/config') return json({ enabled: false })
    if (p === '/api/limits') {
      return json({
        maxMovieGb: 10, maxSeasonGb: 25, iptvEnabled: true, mediaEnabled: true, youtubeEnabled: false, musicEnabled: true,
        sonarrEnabled: true, radarrEnabled: true, sabEnabled: true,
      })
    }
    if (p === '/api/policy') return json({})
    if (p === '/api/users') {
      return json({
        users: (DATA.members || []).map(function (n, i) {
          return {
            id: i + 1, username: n.toLowerCase(), title: n, email: n.toLowerCase() + '@household.example', thumb: null,
            role: i === 0 ? 'admin' : 'user', relation: i === 0 ? 'owner' : 'friend', status: i === 4 ? 'pending' : 'accepted',
          }
        }),
      })
    }
    if (p.indexOf('/api/recommender/') === 0) {
      if (!has(p, '/metrics')) return json({})
      var rate = { n: 4, d: 20, rate: 0.2, ci95: [0.08, 0.42] }
      return json({ window_days: 30, impressions: 20, metrics: { added_rate: rate, click_rate: rate, like_rate: rate, dislike_rate: rate } })
    }
    if (p.indexOf('/api/tonight') === 0) return json({ items: [], source: 'none', room: [], household: [] })
    if (p.indexOf('/api/suggestions/movie') === 0) {
      return json({ source: 'recommender', diag: null, items: MOVIES.slice(4, 12).map(function (m) { return { id: m.tmdbId, title: m.title, year: m.year, posterPath: '/' + slug(m.title) + '.jpg' } }) })
    }
    if (p.indexOf('/api/suggestions/tv') === 0) {
      return json({ source: 'recommender', diag: null, items: SERIES.map(function (s) { return { id: s.tmdbId, title: s.title, year: s.year, posterPath: '/' + slug(s.title) + '.jpg' } }) })
    }
    if (p.indexOf('/api/feedback') === 0) {
      return method === 'GET' ? json({ movie: { liked: [], disliked: [] }, tv: { liked: [], disliked: [] } }) : json({})
    }
    if (p.indexOf('/api/radarr/api/v3/') === 0) {
      if (p === '/api/radarr/api/v3/movie') return json(MOVIES)
      if (has(p, '/movie/lookup')) return json(lookup(MOVIES, (q.get('term') || '').toLowerCase(), 'tmdbId'))
      if (/\/queue$/.test(p)) return json({ page: 1, pageSize: 200, totalRecords: 0, records: [] })
      return json([])
    }
    if (p.indexOf('/api/sonarr/api/v3/') === 0) {
      if (p === '/api/sonarr/api/v3/series') return json(SERIES)
      if (has(p, '/series/lookup')) return json(lookup(SERIES, (q.get('term') || '').toLowerCase(), 'tmdbId'))
      if (/\/queue$/.test(p)) return json({ page: 1, pageSize: 200, totalRecords: 0, records: [] })
      return json([])
    }
    if (p.indexOf('/api/sab/') === 0) {
      if (q.get('mode') === 'history') return json({ history: { slots: [], total_size: '0', month_size: '0', week_size: '0', day_size: '0' } })
      var names = DATA.downloads || []
      return json({
        queue: {
          status: 'Downloading', speedlimit: '', speed: '5.5', sizeleft: '6.5 GB', size: '11 GB', eta: '', timeleft: '0:12:00',
          paused: false, diskspace1: '100', diskspacetotal1: '1000', diskspace2: '100', diskspacetotal2: '1000',
          slots: names.map(function (filename, i) {
            return {
              nzo_id: 'demo-' + i, filename: filename, cat: i === 1 ? 'tv' : 'movies', status: i === 0 ? 'Downloading' : 'Queued',
              size: '5 GB', sizeleft: i === 0 ? '2 GB' : '5 GB', percentage: i === 0 ? '60' : '0', timeleft: '0:0' + (5 + i) + ':00', index: i,
            }
          }),
        },
      })
    }
    if (p.indexOf('/api/grabs/') === 0) return json({ events: [] })
    if (p.indexOf('/api/usage/') === 0) return json([])
    if (p.indexOf('/api/tmdb/') === 0) return json({ cast: [] })
    if (p.indexOf('/api/devices/') === 0) return json({ devices: [] })

    if (p.indexOf('/api/media/') === 0) {
      var grant = /\/playback\/(episode|movie|video|track)\/(\d+)$/.exec(p)
      if (grant) {
        return json({
          delivery: 'hls', url: MEDIA.vod, durationSecs: (DATA.vod && DATA.vod.durationSecs) || 24,
          subtitle: { url: MEDIA.subs, language: 'eng', forced: false },
        })
      }
      var eps = /\/shows\/(\d+)\/episodes$/.exec(p)
      if (eps) return json({ items: episodesOf(Number(eps[1])) })
      if (/\/shows$/.test(p)) return json({ items: MEDIA_SHOWS, total: MEDIA_SHOWS.length })
      if (/\/movies$/.test(p)) return json({ items: MEDIA_MOVIES, total: MEDIA_MOVIES.length })
      if (/\/episodes$/.test(p)) {
        var term = (q.get('q') || '').toLowerCase()
        var found = []
        if (term) {
          MEDIA_SHOWS.forEach(function (s) {
            episodesOf(s.id).forEach(function (e) {
              if (has(e.title, term) && found.length < 6) found.push(e)
            })
          })
        }
        return json({ items: found, total: found.length })
      }
      if (/\/markers$/.test(p)) return json({ items: [] })
      if (/\/watch$/.test(p)) {
        if (method !== 'GET') return json({ ok: true })
        var show = MEDIA_SHOWS[0]
        var movie = MEDIA_MOVIES[2]
        return json({
          items: [
            {
              media_kind: 'episode', media_id: show.id * 10 + 2, show_id: show.id, position_secs: 8, duration_secs: 24,
              watched_at: new Date(Date.now() - 3600000).toISOString(), completed: 0,
              title: EP_TITLES[1], show_title: show.title, poster_path: '/' + slug(show.title) + '.jpg', season: 1, episode: 2,
            },
            {
              media_kind: 'movie', media_id: movie.id, position_secs: 6, duration_secs: 24,
              watched_at: new Date(Date.now() - 2 * day).toISOString(), completed: 0, title: movie.title,
              poster_path: '/' + slug(movie.title) + '.jpg',
            },
          ],
        })
      }
      if (p === '/api/media/music/artists') {
        return json({ items: ARTISTS.map(function (a) { return { id: a.id, name: a.name, album_count: a.album_count } }), total: ARTISTS.length })
      }
      if (p === '/api/media/music/albums') {
        var albums = ALBUMS.filter(function (a) { return String(a.artist_id) === q.get('artist_id') })
        return json({ items: albums, total: albums.length })
      }
      if (p === '/api/media/music/tracks') {
        var tracks = TRACKS.filter(function (t) { return String(t.album_id) === q.get('album_id') })
        return json({ items: tracks, total: tracks.length })
      }
      return json({ items: [], total: 0 })
    }

    if (p.indexOf('/api/iptv/') === 0) {
      if (/index\.m3u8$/.test(p)) return { status: 200, type: 'application/vnd.apple.mpegurl', body: livePlaylist() }
      if (/\/grant$/.test(p)) {
        var id = p.split('/').slice(-2)[0]
        return json({ url: '/api/iptv/stream/live/' + id + '/index.m3u8?t=demo', delivery: 'hls', sessionId: 'live:' + id })
      }
      if (/\/categories$/.test(p)) return json([{ category_id: 21, name: 'Sports & Entertainment', parent_id: 0 }])
      if (/\/live$/.test(p)) {
        var cq = (q.get('q') || '').toLowerCase()
        var items = cq ? CHANNELS.filter(function (c) { return has(c.name, cq) }) : CHANNELS
        return json({ items: items, total: items.length, limit: 100, offset: 0 })
      }
      if (/\/epg\/grid$/.test(p)) return json(q.get('q') ? [] : grid())
      if (/\/epg\/now$/.test(p)) {
        return json(CHANNELS.slice(0, 4).map(function (c, i) { return { channel_stream_id: c.stream_id, current: nowOn(c, i), next: null } }))
      }
      if (/\/epg\/search$/.test(p)) return json({ hits: [], total: 0 })
      if (/\/sessions$/.test(p)) return json({ self: USER.sub, upstream: { activeConnections: 0, maxConnections: 2, status: 'Active' }, ours: [] })
      if (/\/favorites$/.test(p) && method === 'GET') {
        return json(CHANNELS.slice(0, 4).map(function (c) { return { sub: USER.sub, kind: 'live', item_id: String(c.stream_id), added_ts: added(1) } }))
      }
      if (method === 'DELETE') return { status: 204, type: 'application/json', body: '' }
      if (/\/(history|recordings)$/.test(p)) return json([])
      return json({})
    }
    return json({})
  }

  function apiUrl(input) {
    try {
      var u = new URL(input, document.baseURI)
      return u.pathname.indexOf('/api/') === 0 ? u : null
    } catch (e) {
      return null
    }
  }

  function headerMap(headers) {
    var out = {}
    if (!headers) return out
    if (typeof headers.forEach === 'function') {
      headers.forEach(function (v, k) { out[String(k).toLowerCase()] = v })
    } else {
      Object.keys(headers).forEach(function (k) { out[k.toLowerCase()] = headers[k] })
    }
    return out
  }

  // fetch
  var realFetch = window.fetch ? window.fetch.bind(window) : null
  window.fetch = function (input, init) {
    var raw = typeof input === 'string' ? input : input && input.url ? input.url : String(input)
    var url = apiUrl(raw)
    if (!url) return realFetch(input, init)
    // Artwork asked for by fetch (TV mode loads protected covers that way)
    // is the static poster file.
    var art = artFor(url.pathname)
    if (art) {
      // The app would show this from a blob: URL, which a strict img-src
      // refuses. Hand it a blob that createObjectURL (below) maps straight
      // back to the static file.
      var tagged = new window.Blob([], { type: 'image/svg+xml' })
      tagged.__eexDemoArt = art
      return Promise.resolve({ ok: true, status: 200, blob: function () { return Promise.resolve(tagged) } })
    }
    var headers = headerMap((init && init.headers) || (input && input.headers))
    var method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase()
    var signal = init && init.signal
    return new Promise(function (resolve, reject) {
      setTimeout(function () {
        if (signal && signal.aborted) {
          var aborted = new Error('The operation was aborted.')
          aborted.name = 'AbortError'
          reject(aborted)
          return
        }
        var r = route({ method: method, url: url, headers: headers, body: init && init.body })
        resolve(new Response(r.status === 204 ? null : r.body, { status: r.status, headers: { 'Content-Type': r.type } }))
      }, 40)
    })
  }

  // XMLHttpRequest (hls.js loads the live playlist this way)
  var XHR = window.XMLHttpRequest
  if (XHR) {
    var open = XHR.prototype.open
    var send = XHR.prototype.send
    var setHeader = XHR.prototype.setRequestHeader
    XHR.prototype.open = function (method, url) {
      var target = apiUrl(url)
      this.__eexDemo = target ? { method: String(method).toUpperCase(), url: target, headers: {} } : null
      if (!target) return open.apply(this, arguments)
      return undefined
    }
    XHR.prototype.setRequestHeader = function (name, value) {
      if (!this.__eexDemo) return setHeader.apply(this, arguments)
      this.__eexDemo.headers[String(name).toLowerCase()] = value
      return undefined
    }
    XHR.prototype.send = function (body) {
      var demo = this.__eexDemo
      if (!demo) return send.apply(this, arguments)
      var xhr = this
      setTimeout(function () {
        var r = route({ method: demo.method, url: demo.url, headers: demo.headers, body: body })
        var text = r.body
        var response = text
        if (xhr.responseType === 'json') response = text ? JSON.parse(text) : null
        else if (xhr.responseType === 'arraybuffer') response = new window.TextEncoder().encode(text).buffer
        var define = function (key, value) {
          Object.defineProperty(xhr, key, { value: value, configurable: true })
        }
        define('readyState', 4)
        define('status', r.status)
        define('statusText', r.status === 200 ? 'OK' : '')
        define('responseURL', demo.url.href)
        define('response', response)
        if (xhr.responseType === '' || xhr.responseType === 'text') define('responseText', text)
        xhr.getResponseHeader = function (name) {
          return String(name).toLowerCase() === 'content-type' ? r.type : null
        }
        xhr.getAllResponseHeaders = function () {
          return 'content-type: ' + r.type + '\r\n'
        }
        ;['readystatechange', 'load', 'loadend'].forEach(function (type) {
          var event
          try {
            event = new window.ProgressEvent(type, { lengthComputable: true, loaded: text.length, total: text.length })
          } catch (e) {
            event = new Event(type)
          }
          xhr.dispatchEvent(event)
        })
      }, 30)
      return undefined
    }
    XHR.prototype.abort = (function (abort) {
      return function () {
        if (!this.__eexDemo) return abort.apply(this, arguments)
        return undefined
      }
    })(XHR.prototype.abort)
  }

  // ── artwork: /api/media/images/* -> demo/art/*.svg ─────────────────────
  var createObjectURL = URL.createObjectURL
  URL.createObjectURL = function (object) {
    if (object && object.__eexDemoArt) return object.__eexDemoArt
    return createObjectURL.apply(URL, arguments)
  }
  var ART = {}
  ;(DATA.art || []).forEach(function (name) { ART[name] = true })
  function artFor(value) {
    if (typeof value !== 'string' || value.indexOf('/api/media/images/') < 0) return null
    var m = /\/api\/media\/images\/([a-z]+)\/([A-Za-z0-9]+)/.exec(value)
    if (!m) return null
    var name = m[1] === 'tmdb' ? m[2] : m[1] + m[2]
    return here('demo/art/' + (ART[name] ? name : 'fallback') + '.svg')
  }
  var setAttribute = Element.prototype.setAttribute
  Element.prototype.setAttribute = function (name, value) {
    if (this.tagName === 'IMG') {
      var key = String(name).toLowerCase()
      if (key === 'src') {
        var art = artFor(value)
        if (art) return setAttribute.call(this, name, art)
      }
      // One file per poster: the size variants would only repeat it.
      if (key === 'srcset' && typeof value === 'string' && value.indexOf('/api/media/images/') >= 0) return undefined
    }
    return setAttribute.apply(this, arguments)
  }
  ;['src', 'srcset'].forEach(function (prop) {
    var d = Object.getOwnPropertyDescriptor(HTMLImageElement.prototype, prop)
    if (!d || !d.set) return
    Object.defineProperty(HTMLImageElement.prototype, prop, {
      configurable: true,
      enumerable: d.enumerable,
      get: d.get,
      set: function (value) {
        if (prop === 'src') return d.set.call(this, artFor(value) || value)
        if (typeof value === 'string' && value.indexOf('/api/media/images/') >= 0) return undefined
        return d.set.call(this, value)
      },
    })
  })

  // ── styles ─────────────────────────────────────────────────────────────
  // The legacy bundle carries its CSS inside the scripts and injects it as
  // <style> elements, which a policy without 'unsafe-inline' styles refuses
  // (and reports). The demo's index.html links the same stylesheet as a
  // file (compat/styles.css), so the injected copies are simply not added.
  ;['appendChild', 'insertBefore'].forEach(function (method) {
    var original = window.HTMLHeadElement.prototype[method]
    window.HTMLHeadElement.prototype[method] = function (node) {
      if (node && node.tagName === 'STYLE') return node
      return original.apply(this, arguments)
    }
  })

  // ── the on-page remote ─────────────────────────────────────────────────
  var KEYS = {
    ArrowUp: { key: 'ArrowUp', keyCode: 38 },
    ArrowDown: { key: 'ArrowDown', keyCode: 40 },
    ArrowLeft: { key: 'ArrowLeft', keyCode: 37 },
    ArrowRight: { key: 'ArrowRight', keyCode: 39 },
    Enter: { key: 'Enter', keyCode: 13 },
    Back: { key: 'GoBack', keyCode: 10009 },
    MediaPlayPause: { key: 'MediaPlayPause', keyCode: 179 },
    ChannelUp: { key: 'ChannelUp', keyCode: 427 },
    ChannelDown: { key: 'ChannelDown', keyCode: 428 },
  }
  function press(name) {
    var spec = KEYS[name]
    if (!spec) return
    var target = document.activeElement || document.body
    var down = new KeyboardEvent('keydown', { key: spec.key, keyCode: spec.keyCode, which: spec.keyCode, bubbles: true, cancelable: true })
    var claimed = !target.dispatchEvent(down)
    // A real Enter keydown also clicks a focused button or link; a scripted
    // one does not, so finish what the browser would have done.
    if (name === 'Enter' && !claimed && target && /^(BUTTON|A|SUMMARY)$/.test(target.tagName)) target.click()
    target = document.activeElement || document.body
    target.dispatchEvent(new KeyboardEvent('keyup', { key: spec.key, keyCode: spec.keyCode, which: spec.keyCode, bubbles: true, cancelable: true }))
  }
  window.addEventListener('message', function (event) {
    var data = event.data
    if (!data || data.type !== 'eex-key' || typeof data.key !== 'string') return
    // Only the page that embeds the demo (or the demo itself) drives it.
    if (event.source !== window.parent && event.source !== window) return
    press(data.key)
  })
  window.__EEX_DEMO__ = { press: press }
  try {
    if (window.parent && window.parent !== window) window.parent.postMessage({ type: 'eex-demo-ready' }, '*')
  } catch (e) {
    /* no parent to tell */
  }
})()
