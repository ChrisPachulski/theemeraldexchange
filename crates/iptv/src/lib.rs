//! iptv service: sole owner of `iptv.db` and the only process that dials the
//! Xtream provider and the household's network tuners (`tuner`). Hono keeps auth and policy and forwards `/api/iptv/*` and
//! `/api/dvr/*` here (see `api`); the binary also runs the catalog + EPG sync
//! scheduler, the DVR recorder, ad break detection on finished recordings and
//! the nightly iptv.db snapshot.

pub mod ad_detect;
pub mod api;
pub mod backup;
pub mod catalog;
pub mod concurrency;
pub mod config;
pub mod db;
pub mod dvr;
pub mod egress;
pub mod epg;
pub mod epg_resolve;
pub mod feed_checks;
pub mod feed_sweep;
pub mod feed_verify;
pub mod fingerprint;
#[doc(hidden)]
pub mod fuzz_api;
pub mod hls;
pub mod playlist;
mod provider_check;
pub mod psip;
pub mod psip_guide;
pub mod remux;
pub mod remux_map;
pub mod scheduler;
pub mod serve;
pub mod siblings;
pub mod streams;
pub mod sync;
pub mod tuner;
pub mod tuner_epg;
pub mod upstream;
pub mod xmltv;
pub mod xtream;

#[cfg(test)]
mod livestart_bench;
#[cfg(test)]
mod testpanel;
