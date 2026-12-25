//! Byte, member, and resident-memory budgets for caller-supplied input readers.

use std::cell::Cell;
use std::io::{self, Read, Seek, SeekFrom};

use anyhow::{anyhow, bail, Result};

use super::{InputOptions, MAX_MEMBERS, UNLIMITED_BYTES};

pub(super) struct Budget {
    scan_used: Cell<u64>,
    decoded_used: Cell<u64>,
    resident_used: Cell<u64>,
    members: Cell<usize>,
    scan_blocked: Cell<bool>,
    pub(super) decoded_blocked: Cell<bool>,
    scan_limit: u64,
    decoded_limit: u64,
    resident_limit: u64,
}

impl Budget {
    pub(super) fn new(options: &InputOptions) -> Self {
        Self {
            scan_used: Cell::new(0),
            decoded_used: Cell::new(0),
            resident_used: Cell::new(0),
            members: Cell::new(0),
            scan_blocked: Cell::new(false),
            decoded_blocked: Cell::new(false),
            scan_limit: options.scan_bytes,
            decoded_limit: options.decoded_bytes,
            resident_limit: options.resident_bytes,
        }
    }

    pub(super) fn remaining_scan(&self) -> u64 {
        self.scan_limit.saturating_sub(self.scan_used.get())
    }

    pub(super) fn remaining_decoded(&self) -> u64 {
        self.decoded_limit.saturating_sub(self.decoded_used.get())
    }

    pub(super) fn charge_scan(&self, amount: u64) -> io::Result<()> {
        if self.scan_limit == UNLIMITED_BYTES {
            self.scan_used
                .set(self.scan_used.get().saturating_add(amount));
            return Ok(());
        }
        let next = self
            .scan_used
            .get()
            .checked_add(amount)
            .ok_or_else(|| io::Error::other("input scan budget overflowed"))?;
        if next > self.scan_limit {
            self.scan_blocked.set(true);
            return Err(io::Error::other("input scan budget exhausted"));
        }
        self.scan_used.set(next);
        Ok(())
    }

    pub(super) fn charge_decoded(&self, amount: u64) -> io::Result<()> {
        if self.decoded_limit == UNLIMITED_BYTES {
            self.decoded_used
                .set(self.decoded_used.get().saturating_add(amount));
            return Ok(());
        }
        let next = self
            .decoded_used
            .get()
            .checked_add(amount)
            .ok_or_else(|| io::Error::other("input decoded-byte budget overflowed"))?;
        if next > self.decoded_limit {
            self.decoded_blocked.set(true);
            return Err(io::Error::other("input decoded-byte budget exhausted"));
        }
        self.decoded_used.set(next);
        Ok(())
    }

    pub(super) fn reserve_resident(&self, amount: u64) -> bool {
        if self.resident_limit == UNLIMITED_BYTES {
            self.resident_used
                .set(self.resident_used.get().saturating_add(amount));
            return true;
        }
        let Some(next) = self.resident_used.get().checked_add(amount) else {
            return false;
        };
        if next > self.resident_limit {
            return false;
        }
        self.resident_used.set(next);
        true
    }

    pub(super) fn add_members(&self, amount: usize) -> Result<()> {
        let next = self
            .members
            .get()
            .checked_add(amount)
            .ok_or_else(|| anyhow!("supplied input member count overflowed"))?;
        if next > MAX_MEMBERS {
            bail!("supplied input has more than {MAX_MEMBERS} members");
        }
        self.members.set(next);
        Ok(())
    }

    pub(super) fn exhausted(&self) -> bool {
        self.scan_blocked.get() || self.decoded_blocked.get()
    }
}

/// Charges bytes read from a physical source. ZIP decompression reads are
/// charged here as compressed bytes; `Scanner` charges the resulting decoded
/// bytes when its buffer receives them.
pub(super) struct BudgetedSourceReader<'a, R> {
    reader: R,
    budget: &'a Budget,
}

impl<'a, R> BudgetedSourceReader<'a, R> {
    pub(super) fn new(reader: R, budget: &'a Budget) -> Self {
        Self { reader, budget }
    }
}

impl<R: Read> Read for BudgetedSourceReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let allowed = buffer
            .len()
            .min(self.budget.remaining_scan().min(usize::MAX as u64) as usize);
        if allowed == 0 {
            self.budget.scan_blocked.set(true);
            return Err(io::Error::other("input scan budget exhausted"));
        }
        let read = self.reader.read(&mut buffer[..allowed])?;
        self.budget.charge_scan(read as u64)?;
        Ok(read)
    }
}

impl<R: Seek> Seek for BudgetedSourceReader<'_, R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}
