//! The guard a tenant's pictures run behind (`apps.image_guard`, migration 060, Midgar D92). A picture is checked before,
//! while and after it is painted, held before a model is asked, made one at a time for each person and counted against
//! daily ceilings. Whatever cannot be checked, counted or held is not painted: every wall here is shut when it cannot be
//! read. The app explains and never enforces, because anybody can change the app.
//!
//! `policy` reads the tenant's numbers, `check` judges words and pictures, `strikes` decides who is shut out, `ceilings`
//! holds the day's money, `bank` keeps a subscription's pictures, `purse` is the wallet, `shop` what somebody has without
//! buying it, `till` what happens to packs and refunds, `people` remembers what a person agreed to and got, `jobs` is the row each picture lives in, and `flow` puts
//! them in order. `lookout` is the checks alone, around a tenant that keeps its own way of painting. `live` is what they reach the world through and `door` where requests come in.

pub mod bank;
pub mod ceilings;
pub mod check;
pub mod door;
pub mod flow;
pub mod jobs;
pub mod live;
pub mod lookout;
pub mod news;
pub mod people;
pub mod policy;
pub mod purse;
pub mod refusal;
pub mod shop;
pub mod strikes;
pub mod till;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod flow_tests;
