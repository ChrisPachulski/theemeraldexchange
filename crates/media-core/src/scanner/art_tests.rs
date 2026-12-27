use super::*;
use crate::artwork::Store;
use crate::artwork::fixtures::{encode, gradient};
use image::{DynamicImage, ImageFormat};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::*;
use std::path::PathBuf;

fn png() -> Vec<u8> {
    encode(&DynamicImage::ImageRgb8(gradient(40, 40)), ImageFormat::Png)
}

fn jpeg() -> Vec<u8> {
    encode(
        &DynamicImage::ImageRgb8(gradient(48, 32)),
        ImageFormat::Jpeg,
    )
}

/// Copy the committed untagged fixture `tiny.{ext}` to `dest`.
fn fixture(ext: &str, dest: &Path) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/audio")
        .join(format!("tiny.{ext}"));
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(src, dest).unwrap();
    dest.to_path_buf()
}

/// Write `pictures` into the file's primary tag through lofty.
fn tag_pictures(path: &Path, pictures: &[(PictureType, MimeType, Vec<u8>)]) {
    let file = lofty::read_from_path(path).unwrap();
    let mut tag = lofty::tag::Tag::new(file.primary_tag_type());
    for (pic_type, mime, data) in pictures {
        tag.push_picture(
            Picture::unchecked(data.clone())
                .pic_type(*pic_type)
                .mime_type(mime.clone())
                .build(),
        );
    }
    tag.save_to_path(path, lofty::config::WriteOptions::default())
        .unwrap();
}

fn cover(mime: MimeType, data: &[u8]) -> Vec<(PictureType, MimeType, Vec<u8>)> {
    vec![(PictureType::CoverFront, mime, data.to_vec())]
}

async fn album_art(db: &Db, album: &str) -> Option<String> {
    sqlx::query_scalar("SELECT art_path FROM albums WHERE title = ?")
        .bind(album)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn index(db: &Db, track: &Path, album: &str, art_dir: &Path) {
    let images = Store::open(art_dir.join("images"), u64::MAX);
    let probe = FileProbe {
        format_tags: [("artist", "A"), ("album", album)]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..FileProbe::default()
    };
    let size = std::fs::metadata(track).unwrap().len() as i64;
    let mtime = format!("{size}-{}", track.display());
    index_music_file(
        db,
        track.to_str().unwrap(),
        size,
        &mtime,
        &probe,
        "t",
        Some((art_dir, &images)),
    )
    .await
    .unwrap();
}

#[test]
fn cover_front_is_preferred_else_the_first_picture() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (png(), jpeg());

    let mp3 = fixture("mp3", &dir.path().join("a.mp3"));
    tag_pictures(
        &mp3,
        &[
            (PictureType::Other, MimeType::Png, a.clone()),
            (PictureType::CoverFront, MimeType::Jpeg, b.clone()),
        ],
    );
    assert_eq!(read_embedded_art(&mp3), Some((b.clone(), "jpg")));

    let mp3 = fixture("mp3", &dir.path().join("b.mp3"));
    tag_pictures(
        &mp3,
        &[
            (PictureType::CoverBack, MimeType::Png, a.clone()),
            (PictureType::Artist, MimeType::Jpeg, b),
        ],
    );
    assert_eq!(read_embedded_art(&mp3), Some((a, "png")));

    // Untagged and unreadable files have none.
    assert_eq!(
        read_embedded_art(&fixture("flac", &dir.path().join("c.flac"))),
        None
    );
    std::fs::write(dir.path().join("junk.mp3"), b"not audio").unwrap();
    assert_eq!(read_embedded_art(&dir.path().join("junk.mp3")), None);
}

#[tokio::test]
async fn embedded_only_mp3_m4b_and_flac_each_yield_album_art() {
    let db = Db::connect_memory().await.unwrap();
    let lib = tempfile::tempdir().unwrap();
    let art_dir = tempfile::tempdir().unwrap();
    for (ext, name, mime, data, want_ext) in [
        ("mp3", "01 a.mp3", MimeType::Jpeg, jpeg(), "jpg"),
        ("m4a", "book.m4b", MimeType::Png, png(), "png"),
        ("flac", "01 a.flac", MimeType::Png, png(), "png"),
    ] {
        let track = fixture(ext, &lib.path().join(ext).join(name));
        tag_pictures(&track, &cover(mime, &data));
        index(&db, &track, ext, art_dir.path()).await;

        let id: i64 = sqlx::query_scalar("SELECT id FROM albums WHERE title = ?")
            .bind(ext)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let want = art_dir.path().join(format!("album_{id}.{want_ext}"));
        assert_eq!(album_art(&db, ext).await.as_deref(), want.to_str(), "{ext}");
        assert_eq!(std::fs::read(&want).unwrap(), data, "{ext} bytes");
    }
}

#[tokio::test]
async fn folder_art_wins_over_embedded_art() {
    let db = Db::connect_memory().await.unwrap();
    let lib = tempfile::tempdir().unwrap();
    let art_dir = tempfile::tempdir().unwrap();
    let folder = lib.path().join("Folder.PNG");
    std::fs::write(&folder, png()).unwrap();
    let track = fixture("mp3", &lib.path().join("01.mp3"));
    tag_pictures(&track, &cover(MimeType::Jpeg, &jpeg()));

    index(&db, &track, "Haunt", art_dir.path()).await;
    assert_eq!(album_art(&db, "Haunt").await.as_deref(), folder.to_str());
    assert_eq!(std::fs::read_dir(art_dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn no_art_stays_null_and_set_art_is_never_rewritten() {
    let db = Db::connect_memory().await.unwrap();
    let lib = tempfile::tempdir().unwrap();
    let art_dir = tempfile::tempdir().unwrap();

    let bare = fixture("flac", &lib.path().join("bare/01.flac"));
    index(&db, &bare, "Bare", art_dir.path()).await;
    index(&db, &bare, "Bare", art_dir.path()).await;
    assert_eq!(album_art(&db, "Bare").await, None);

    let track = fixture("mp3", &lib.path().join("art/01.mp3"));
    tag_pictures(&track, &cover(MimeType::Jpeg, &jpeg()));
    index(&db, &track, "Art", art_dir.path()).await;
    let art = album_art(&db, "Art").await.unwrap();
    std::fs::write(&art, b"sentinel").unwrap();
    tag_pictures(&track, &cover(MimeType::Png, &png()));
    index(&db, &track, "Art", art_dir.path()).await;
    assert_eq!(album_art(&db, "Art").await.as_deref(), Some(art.as_str()));
    assert_eq!(std::fs::read(&art).unwrap(), b"sentinel");
    assert_eq!(std::fs::read_dir(art_dir.path()).unwrap().count(), 1);
}

#[tokio::test]
#[cfg(unix)]
async fn pruned_album_takes_its_art_and_cached_variants() {
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let db = Db::connect_memory().await.unwrap();
    let lib = tempfile::tempdir().unwrap();
    let art_dir = tempfile::tempdir().unwrap();
    let images_dir = tempfile::tempdir().unwrap();
    let images = Store::open(images_dir.path().to_path_buf(), u64::MAX);
    let track = fixture("mp3", &lib.path().join("01.mp3"));
    tag_pictures(&track, &cover(MimeType::Jpeg, &jpeg()));
    let roots = vec![lib.path().to_path_buf()];
    let scan = || {
        scan_music_once_with_probe_bin(&db, &roots, art_dir.path(), &images, stub.to_str().unwrap())
    };

    scan().await.unwrap();
    let (id, art): (i64, String) = sqlx::query_as("SELECT id, art_path FROM albums")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert!(Path::new(&art).starts_with(art_dir.path()));
    images
        .put(&format!("album/{id}/342.webp"), b"variant")
        .unwrap();
    images.put("album/999/342.webp", b"other").unwrap();
    sqlx::query("INSERT INTO images (key, blurhash) VALUES (?, 'x'), ('album/999', 'y')")
        .bind(format!("album/{id}"))
        .execute(&db.pool)
        .await
        .unwrap();

    std::fs::remove_file(&track).unwrap();
    assert_eq!(scan().await.unwrap().files_removed, 0);
    std::fs::write(lib.path().join(prune::CONFIRM), "").unwrap();
    assert_eq!(scan().await.unwrap().files_removed, 1);
    let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM images")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(keys, ["album/999"], "the pruned album's row goes with it");
    assert!(!Path::new(&art).exists());
    assert!(
        images
            .cache_path(&format!("album/{id}"))
            .is_some_and(|p| !p.exists())
    );
    assert!(
        images.get("album/999/342.webp").is_some(),
        "other albums keep theirs"
    );
    assert_eq!(images.used_bytes(), 5);
}

#[tokio::test]
#[cfg(unix)]
async fn audiobook_folder_and_embedded_art_and_prune() {
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let db = Db::connect_memory().await.unwrap();
    let lib = tempfile::tempdir().unwrap();
    let art_dir = tempfile::tempdir().unwrap();
    let images_dir = tempfile::tempdir().unwrap();
    let images = Store::open(images_dir.path().to_path_buf(), u64::MAX);

    let folder = lib.path().join("Le Guin/cover.jpg");
    let shelved = fixture("mp3", &lib.path().join("Le Guin/Dispossessed.mp3"));
    std::fs::write(&folder, jpeg()).unwrap();
    tag_pictures(&shelved, &cover(MimeType::Png, &png()));
    let embedded = fixture("m4a", &lib.path().join("Herbert/Dune.m4b"));
    let pic = png();
    tag_pictures(&embedded, &cover(MimeType::Png, &pic));
    let bare = fixture("flac", &lib.path().join("Nobody/Bare.flac"));

    let roots = vec![lib.path().to_path_buf()];
    let scan = || {
        scan_audiobooks_once_with_probe_bin(
            &db,
            &roots,
            art_dir.path(),
            &images,
            stub.to_str().unwrap(),
        )
    };
    let art = |title: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_as::<_, (i64, Option<String>)>(
                "SELECT id, art_path FROM audiobooks WHERE title = ?",
            )
            .bind(title)
            .fetch_one(&db.pool)
            .await
            .unwrap()
        }
    };

    assert_eq!(scan().await.unwrap().files_added, 3);
    assert_eq!(art("Dispossessed").await.1.as_deref(), folder.to_str());
    let (dune, dune_art) = art("Dune").await;
    let want = art_dir.path().join(format!("audiobook_{dune}.png"));
    assert_eq!(dune_art.as_deref(), want.to_str());
    assert_eq!(std::fs::read(&want).unwrap(), pic);
    assert_eq!(art("Bare").await.1, None);

    // Prune: the extracted cover and the variants go; folder art stays.
    images
        .put(&format!("audiobook/{dune}/500.webp"), b"v")
        .unwrap();
    std::fs::remove_file(&embedded).unwrap();
    std::fs::remove_file(&shelved).unwrap();
    drop(bare);
    assert_eq!(scan().await.unwrap().files_removed, 2);
    assert!(!want.exists());
    assert!(images.get(&format!("audiobook/{dune}/500.webp")).is_none());
    assert_eq!(images.used_bytes(), 0);
    assert!(folder.exists(), "folder art belongs to the library");
}
