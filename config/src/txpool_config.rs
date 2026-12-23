// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::{BaseConfig, ConfigModule, StarcoinOpt};
use anyhow::{Context, Result};
use clap::Parser;
use serde::{Deserialize, Serialize};
use starcoin_system::get_free_mem_size;
use starcoin_types::publish_policy::BlockedSenders;
use std::path::PathBuf;
use std::sync::Arc;

pub const DEFAULT_MEM_SIZE: u64 = 128 * 1024 * 1024; // 128M

#[derive(Default, Clone, Debug, Eq, PartialEq, Deserialize, Serialize, Parser)]
#[serde(deny_unknown_fields)]
pub struct TxPoolConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[clap(name = "txpool-max-count", long)]
    /// Maximal number of transactions in the pool. default to 4096
    max_count: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[clap(name = "txpool-max-per-sender", long)]
    /// Maximal number of transactions from single sender. default to 128
    max_per_sender: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[clap(name = "txpool-max-mem-usage", long)]
    /// Maximal memory usage. Default to half of current free mem of system.
    max_mem_usage: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[clap(name = "txpool-tx-propagate-interval", long)]
    /// interval(s) of tx propagation timer. default to 2.
    tx_propagate_interval: Option<u64>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[clap(name = "txpool-min-gas-price", long)]
    /// reject transaction whose gas_price is less than the min_gas_price. default to 1.
    min_gas_price: Option<u64>,

    #[serde(skip)]
    #[clap(long = "blocked-senders-file", parse(from_os_str))]
    /// File listing 16-byte 0x-prefixed sender addresses (one per line) whose transactions
    /// this node refuses at txpool admission and block assembly. CLI-only.
    pub blocked_senders_file: Option<PathBuf>,

    #[serde(skip)]
    #[clap(skip)]
    blocked_senders: BlockedSenders,
}

impl TxPoolConfig {
    pub fn set_max_count(&mut self, max_count: u64) {
        self.max_count = Some(max_count);
    }
    pub fn max_count(&self) -> u64 {
        self.max_count.unwrap_or(4096)
    }
    pub fn max_per_sender(&self) -> u64 {
        self.max_per_sender.unwrap_or(128)
    }
    pub fn max_mem_usage(&self) -> u64 {
        self.max_mem_usage
            .unwrap_or_else(|| match get_free_mem_size() {
                Ok(free) => {
                    if free > 0 {
                        free / 2
                    } else {
                        DEFAULT_MEM_SIZE
                    }
                }
                Err(_) => DEFAULT_MEM_SIZE,
            })
    }
    pub fn tx_propagate_interval(&self) -> u64 {
        self.tx_propagate_interval.unwrap_or(2)
    }
    pub fn min_gas_price(&self) -> u64 {
        self.min_gas_price.unwrap_or(1)
    }
    pub fn blocked_senders(&self) -> &BlockedSenders {
        &self.blocked_senders
    }
    pub fn set_blocked_senders(&mut self, blocked_senders: BlockedSenders) {
        self.blocked_senders = blocked_senders;
    }
}

impl ConfigModule for TxPoolConfig {
    fn merge_with_opt(&mut self, opt: &StarcoinOpt, _base: Arc<BaseConfig>) -> Result<()> {
        let txpool_opt = &opt.txpool;
        if let Some(m) = txpool_opt.max_mem_usage.as_ref() {
            self.max_mem_usage = Some(*m);
        }
        if let Some(m) = txpool_opt.max_count.as_ref() {
            self.max_count = Some(*m);
        }
        if let Some(m) = txpool_opt.max_mem_usage.as_ref() {
            self.max_mem_usage = Some(*m);
        }
        if let Some(m) = txpool_opt.tx_propagate_interval.as_ref() {
            self.tx_propagate_interval = Some(*m);
        }
        if let Some(m) = txpool_opt.min_gas_price.as_ref() {
            self.min_gas_price = Some(*m);
        }
        if let Some(path) = txpool_opt.blocked_senders_file.as_ref() {
            let contents = std::fs::read_to_string(path).with_context(|| {
                format!("failed to read blocked senders file {}", path.display())
            })?;
            let blocked = BlockedSenders::parse_str(&contents).with_context(|| {
                format!("failed to parse blocked senders file {}", path.display())
            })?;
            starcoin_logger::prelude::info!(
                "Loaded {} blocked sender address(es) from {}",
                blocked.len(),
                path.display()
            );
            self.blocked_senders_file = Some(path.clone());
            self.blocked_senders = blocked;
        }
        Ok(())
    }
}
