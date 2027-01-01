# Switching from Plex or Jellyfin

Your media files stay where they are. This page is about everything else:
who watched what, where they stopped, and what they marked.

Both imports show what they would change and change nothing until you say so.
Both only read the old server, which can keep running.

## What carries over

| | From Plex | From Jellyfin |
|---|---|---|
| Watched movies and episodes, with the date | Yes | Yes |
| Where you stopped | Yes, if played in the last 16 weeks (older ones on request) | The same |
| Favourites | No | Movies and shows, into the **watchlist** |
| Favourite seasons and episodes | No | No, listed in the report |
| Collections | Yes, except smart ones | No |
| Playlists | No | No |
| Play counts and ratings | No | No |
| People's accounts and passwords | No, each person is invited here | The same |
| Posters, descriptions and matches you edited | No, looked up again here | The same |
| Live TV, recordings, plugins and settings | No | No |
| The Plex or Jellyfin apps you use | No, use this server's web app or its own apps | The same |

Two things behave differently from what you may expect:

- There is no separate favourites list here, so Jellyfin favourites are added to
  the watchlist, the list of things to watch.
- A title you had watched and started again arrives as watched.

## Try the Apple apps first

The iPhone, iPad and Apple TV apps can also connect straight to your existing
Jellyfin or Plex server: enter its address on the first screen. You can browse,
play and resume there without installing this server. Live TV, requests,
invitations and the other features of this server are not available that way.
Nothing is copied; to move your history here, use the steps below.

## Before you start

1. Install the server and point it at the same media folders
   ([README](../README.md)).
2. Wait for the first scan to finish. A title that is not scanned yet cannot be
   matched. You can run the import again later.
3. Invite each person and let them sign in once. History can only go to someone
   who is a member here.

## From Plex

Run one command on the machine that has both servers. The command for each kind
of install, and the usual places of the Plex folder, are in the
[README](../README.md#coming-from-plex-bring-your-watch-history-and-collections).

```bash
emerald --import-plex "/path/to/Plex Media Server"
```

It lists what would change and asks. The Plex owner's history goes to this
server's owner. Name everyone else: `--plex-user "Kim=kim"`.

Titles are matched by TMDB, TheTVDB or IMDb id, else by the same file, else by
exact title and year.

## From Jellyfin

There is no screen for this yet. You send one request to your server, or ask
your coding agent to. You must be an administrator here.

1. In Jellyfin, open **Dashboard → API Keys** and create a key.
2. Save your sign-in as `login.json`: `{"username": "robin", "password": "..."}`.
   This is for a name-and-password account.
3. Save the request as `import.json`, with your Jellyfin address:

   ```json
   { "base_url": "http://192.0.2.10:8096", "api_key": "YOUR_KEY" }
   ```

4. Sign in and send it:

   ```bash
   E=http://localhost:3001
   curl -sS -c cookies.txt -H "Origin: $E" -H "Content-Type: application/json" \
     -d @login.json $E/api/auth/local/login
   curl -sS -b cookies.txt -H "Origin: $E" -H "Content-Type: application/json" \
     -d @import.json $E/api/admin/import/jellyfin
   ```

   The answer lists the Jellyfin users and the members here. Nobody is paired
   for you, not even the owner.

5. Add the pairs to `import.json`, using each member's `sub` from that answer,
   and send the second command again. This is the preview:

   ```json
   {
     "base_url": "http://192.0.2.10:8096",
     "api_key": "YOUR_KEY",
     "users": [{ "jellyfin": "Kim", "member": "local:01ARZ3NDEKTSV4RRFFQ69G5FAV" }]
   }
   ```

6. Read `unmatched`: every title that stays behind, with the reason. To carry
   titles left half-played more than 16 weeks ago, add `"old_positions": true`.
7. Add `"apply": true` and send it once more.
8. Delete `login.json`, `import.json` and `cookies.txt`, and the key in Jellyfin.

A movie or show is matched by its TMDB, TheTVDB or IMDb id only. The same title
and year is not enough, so a title without an id in Jellyfin is listed and left
out. An episode is matched by its show's id, then by its file or its season and
episode number.

In the five-container install media-core makes the backup and writes the history,
because the web server there may only read the library database. Nothing in the
steps changes, but the `backup` path in the answer is media-core's own:
`/data/backups` is `media-core-db/backups` on the host. Update both containers
first.

All fields and errors are in the [API reference](API.md#apiadminimportjellyfin).

## Running it again, and undoing it

- Whatever is newer here stays. Running an import again adds only what is new,
  and a title marked unwatched here stays that way.
- One exception: a Jellyfin favourite that someone has since removed from the
  watchlist is added again if you apply again.
- Before it writes, each import backs up the library database and tells you the
  file. To undo the history: stop the server, copy that file over `media.db`,
  delete `media.db-wal` and `media.db-shm` beside it, and start again. This also
  undoes everything else since the import.
- The backup does not hold the watchlist. Remove unwanted titles there by hand;
  the answer lists the ones that were added.
