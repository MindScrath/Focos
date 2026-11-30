//! ELF 启动随机数与时钟。平台未提供种子或 RTC 时向调用者报告缺失。
use rand_chacha::{
    ChaCha20Rng,
    rand_core::{RngCore, SeedableRng},
};
use spin::{Mutex, Once};

static ENTROPY: Mutex<Option<ChaCha20Rng>> = Mutex::new(None);
static WALL_CLOCK: Once<(u64, u64, u64)> = Once::new();

pub fn init(seed: Option<[u8; 32]>, realtime: Option<(u64, u64)>, frequency: u64) {
    *ENTROPY.lock() = seed.map(ChaCha20Rng::from_seed);
    if let Some((epoch, ticks)) = realtime {
        WALL_CLOCK.call_once(|| (epoch, ticks, frequency));
    }
}

pub fn random(dst: &mut [u8]) -> bool {
    if let Some(rng) = ENTROPY.lock().as_mut() {
        rng.fill_bytes(dst);
        true
    } else {
        false
    }
}

pub fn realtime_ns() -> Option<u64> {
    let &(epoch, start, freq) = WALL_CLOCK.get()?;
    let elapsed = u128::from(crate::hal::read_time().saturating_sub(start)) * 1_000_000_000
        / u128::from(freq);
    epoch.checked_add(u64::try_from(elapsed).ok()?)
}
