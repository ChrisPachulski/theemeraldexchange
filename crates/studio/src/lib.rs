//! Emerald Studio: the multi-tenant streaming service businesses rent to sell their own films. A separate binary; the home product does not link it.

pub mod api;
pub mod auth;
pub mod billing;
pub mod billing_api;
pub mod branding;
pub mod config;
pub mod db;
pub mod demo;
pub mod entitlements;
pub mod error;
pub mod ids;
pub mod media;
pub mod move_api;
pub mod moving;
pub mod routes;
pub mod state;
pub mod tenancy;
pub mod web;
