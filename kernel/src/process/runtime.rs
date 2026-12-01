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

/// 无 DTB 种子时仍提供 libc 要求的 16 字节 AT_RANDOM。时钟只作启动兜底，
/// 不初始化熵池，应用请求 getrandom 时仍会收到永久不可用的错误。
pub fn startup_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    if !random(&mut bytes) {
        let mut rng = ChaCha20Rng::seed_from_u64(crate::hal::read_time());
        rng.fill_bytes(&mut bytes);
    }
    bytes
}

pub fn realtime_ns() -> Option<u64> {
    let &(epoch, start, freq) = WALL_CLOCK.get()?;
    let elapsed = u128::from(crate::hal::read_time().saturating_sub(start)) * 1_000_000_000
        / u128::from(freq);
    epoch.checked_add(u64::try_from(elapsed).ok()?)
}

/// 平台是否提供了可信随机种子。没有种子时不暴露 `/dev/urandom`，
/// 也不给用户态返回任何可预测的字节。
pub fn seeded() -> bool {
    ENTROPY.lock().is_some()
}

/// `/dev/urandom` 的熵源。只转发真实种子初始化的 ChaCha20；平台不给种子时
/// 返回 `false`，由调用方把失败如实报给用户态，不用时钟凑数。
pub struct DevRandom;

impl crate::fs::RandomIo for DevRandom {
    fn fill(&self, buf: &mut [u8]) -> bool {
        random(buf)
    }
}
