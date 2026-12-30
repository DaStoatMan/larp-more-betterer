//! Boot quality-table switches adapted from Tequila/VK, based on Beer's retail grid findings.

pub(super) const BASE: usize = 0x06b4_d760;
pub(super) const STRIDE: usize = 0x100;
pub(super) const GRID: usize = 0x20;
const SIZE: usize = 4 * STRIDE;
const HALF: [u8; 12] = [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];
const FULL: [u8; 12] = [0; 12];
const SWITCHES: [usize; 3] = [GRID, STRIDE + GRID, 2 * STRIDE + GRID];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Baseline {
    Half,
    Full,
}

impl Baseline {
    pub(super) fn shift(self) -> u32 {
        u32::from(self == Self::Half)
    }
}

fn baseline(table: &[u8]) -> Option<Baseline> {
    let table = table.get(..SIZE)?;
    let switches = |at| &table[at..at + FULL.len()];
    if switches(3 * STRIDE + GRID) != FULL {
        return None;
    }
    if SWITCHES.into_iter().all(|at| switches(at) == HALF) {
        Some(Baseline::Half)
    } else if SWITCHES.into_iter().all(|at| switches(at) == FULL) {
        Some(Baseline::Full)
    } else {
        None
    }
}

fn patched(table: &[u8]) -> Result<Option<[u8; SIZE]>, &'static str> {
    match baseline(table) {
        Some(Baseline::Full) => Ok(None),
        Some(Baseline::Half) => {
            let mut full: [u8; SIZE] = table[..SIZE].try_into().unwrap();
            for at in SWITCHES {
                full[at..at + FULL.len()].copy_from_slice(&FULL);
            }
            Ok(Some(full))
        }
        None => Err("unexpected reflection quality table"),
    }
}

pub(super) struct Patch {
    start: usize,
    stock: [u8; SIZE],
    full: Option<[u8; SIZE]>,
}

/// Inspect the mapped retail image before the title starts.
pub(super) unsafe fn prepare(base: usize, size: usize, hash: &str) -> Result<Patch, &'static str> {
    if !hash.eq_ignore_ascii_case(larp_game::RETAIL_BLAKE3) {
        return Err("unsupported retail build");
    }
    if BASE + SIZE > size {
        return Err("reflection quality table is outside the image");
    }
    let start = base
        .checked_add(BASE)
        .and_then(|start| start.checked_add(SIZE).map(|_| start))
        .ok_or("invalid reflection quality table address")?;
    let stock = unsafe { (start as *const [u8; SIZE]).read() };
    let full = patched(&stock)?;
    Ok(Patch { start, stock, full })
}

impl Patch {
    /// The image must still be mapped and the title must not have started.
    /// All four rows are compared in one loader operation within one data page.
    pub(super) unsafe fn apply(self) -> Result<(), larp_loader::DetourError> {
        if let Some(full) = self.full {
            unsafe { larp_loader::patch_data(self.start, &self.stock, &full) }?;
        } else if unsafe { (self.start as *const [u8; SIZE]).read() } != self.stock {
            // Even a no-op must still match the baseline the controllers will capture.
            return Err(larp_loader::DetourError::OtherCode(self.start));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stock() -> [u8; SIZE] {
        let mut table = [0xa5; SIZE];
        for at in [0x20, 0x120, 0x220] {
            table[at..at + 12].copy_from_slice(&HALF);
        }
        table[0x320..0x32c].copy_from_slice(&FULL);
        table
    }

    #[test]
    fn only_low_medium_and_high_switches_change_and_reapplying_is_a_no_op() {
        let stock = stock();
        assert_eq!(baseline(&stock), Some(Baseline::Half));
        let full = patched(&stock).unwrap().unwrap();
        let mut expected = stock;
        for at in [0x20, 0x120, 0x220] {
            expected[at..at + 12].fill(0);
        }
        assert_eq!(full, expected);
        assert_eq!(baseline(&full), Some(Baseline::Full));
        assert_eq!(patched(&full), Ok(None));
    }

    #[test]
    fn stale_stock_and_already_full_tables_are_rejected_without_writes() {
        let _serial = super::super::title_guard::serial();
        let image = super::super::title_guard::Guarded::new(BASE + SIZE);
        let table = (image.base + BASE) as *mut [u8; SIZE];
        for initial in [stock(), patched(&stock()).unwrap().unwrap()] {
            for offset in [
                GRID,
                STRIDE + GRID + 4,
                2 * STRIDE + GRID + 8,
                3 * STRIDE + GRID,
                SIZE - 1,
            ] {
                unsafe {
                    table.write(initial);
                    let patch = prepare(image.base, BASE + SIZE, larp_game::RETAIL_BLAKE3).unwrap();
                    let mut changed = initial;
                    changed[offset] ^= 1;
                    table.write(changed);
                    assert!(patch.apply().is_err());
                    assert_eq!(table.read(), changed);
                }
            }
        }
    }

    #[test]
    fn address_overflow_is_rejected_before_reading_the_table() {
        assert_eq!(
            unsafe { prepare(usize::MAX - BASE, BASE + SIZE, larp_game::RETAIL_BLAKE3) }.err(),
            Some("invalid reflection quality table address"),
        );
    }

    #[test]
    fn refuses_short_mixed_or_unexpected_rows() {
        let stock = stock();
        assert!(patched(&stock[..SIZE - 1]).is_err());
        for at in [0x21, 0x124, 0x228, 0x320] {
            let mut malformed = stock;
            malformed[at] ^= 1;
            assert!(patched(&malformed).is_err());
        }
        let mut mixed = stock;
        mixed[0x120..0x12c].fill(0);
        assert!(patched(&mixed).is_err());
    }

    #[test]
    fn refuses_to_read_an_unknown_or_truncated_image() {
        assert_eq!(
            unsafe { prepare(0, BASE + SIZE, "unknown") }.err(),
            Some("unsupported retail build")
        );
        assert_eq!(
            unsafe { prepare(0, BASE + SIZE - 1, larp_game::RETAIL_BLAKE3) }.err(),
            Some("reflection quality table is outside the image")
        );
    }
}
