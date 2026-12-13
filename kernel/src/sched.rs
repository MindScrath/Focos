//! 单核运行队列。任务的策略和优先级决定所在队列。

use alloc::collections::VecDeque;

pub const SCHED_NORMAL: i32 = 0;
pub const SCHED_FIFO: i32 = 1;
pub const SCHED_RR: i32 = 2;
pub const SCHED_BATCH: i32 = 3;
pub const SCHED_IDLE: i32 = 5;
pub const SCHED_DEADLINE: i32 = 6;
pub const SCHED_RESET_ON_FORK: i32 = 0x4000_0000;
pub const SCHED_FLAG_RESET_ON_FORK: u64 = 0x01;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SchedRank {
    Idle,
    Normal,
    Realtime(u8),
    Deadline,
}

impl SchedRank {
    pub fn from_policy(policy: i32, priority: i32) -> Self {
        match policy {
            SCHED_IDLE => Self::Idle,
            SCHED_FIFO | SCHED_RR => {
                assert!((1..=99).contains(&priority));
                Self::Realtime(priority as u8)
            }
            SCHED_DEADLINE => Self::Deadline,
            _ => Self::Normal,
        }
    }
}

pub trait SchedEntity {
    fn pid(&self) -> usize;
    fn sched_class(&self) -> SchedRank;
    /// 区分同一等级的策略，例如共享实时队列的 FIFO 与 RR。
    fn sched_policy(&self) -> i32;
}

pub struct RunQueue<T> {
    deadline: VecDeque<T>,
    rt: [VecDeque<T>; 100],
    rt_bitmap: u128,
    normal: VecDeque<T>,
    idle: VecDeque<T>,
    len: usize,
}

impl<T: SchedEntity> Default for RunQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: SchedEntity> RunQueue<T> {
    pub const fn new() -> Self {
        Self {
            deadline: VecDeque::new(),
            rt: [const { VecDeque::new() }; 100],
            rt_bitmap: 0,
            normal: VecDeque::new(),
            idle: VecDeque::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn bucket(&mut self, rank: SchedRank) -> &mut VecDeque<T> {
        match rank {
            SchedRank::Deadline => &mut self.deadline,
            SchedRank::Realtime(priority @ 1..=99) => &mut self.rt[usize::from(priority)],
            SchedRank::Realtime(_) => panic!("invalid realtime priority"),
            SchedRank::Normal => &mut self.normal,
            SchedRank::Idle => &mut self.idle,
        }
    }

    #[allow(clippy::result_unit_err)]
    pub fn try_reserve_one(&mut self, rank: SchedRank) -> Result<(), ()> {
        self.bucket(rank).try_reserve(1).map_err(|_| ())
    }

    #[allow(clippy::result_unit_err)]
    pub fn try_reserve(&mut self, rank: SchedRank, additional: usize) -> Result<(), ()> {
        self.bucket(rank).try_reserve(additional).map_err(|_| ())
    }

    fn pushed(&mut self, rank: SchedRank) {
        self.len += 1;
        if let SchedRank::Realtime(priority) = rank {
            self.rt_bitmap |= 1u128 << priority;
        }
    }

    fn removed(&mut self, rank: SchedRank) {
        self.len -= 1;
        if let SchedRank::Realtime(priority) = rank
            && self.rt[usize::from(priority)].is_empty()
        {
            self.rt_bitmap &= !(1u128 << priority);
        }
    }

    pub fn push_back(&mut self, item: T) {
        let rank = item.sched_class();
        self.bucket(rank).push_back(item);
        self.pushed(rank);
    }

    pub fn push_front(&mut self, item: T) {
        let rank = item.sched_class();
        self.bucket(rank).push_front(item);
        self.pushed(rank);
    }

    pub fn pop_front(&mut self) -> Option<T> {
        let rank = self.highest_rank()?;
        let item = self.bucket(rank).pop_front();
        self.removed(rank);
        item
    }

    fn rt_end(&self) -> usize {
        (u128::BITS - self.rt_bitmap.leading_zeros()) as usize
    }

    pub fn highest_rank(&self) -> Option<SchedRank> {
        if !self.deadline.is_empty() {
            Some(SchedRank::Deadline)
        } else if self.rt_bitmap != 0 {
            Some(SchedRank::Realtime(
                (127 - self.rt_bitmap.leading_zeros()) as u8,
            ))
        } else if !self.normal.is_empty() {
            Some(SchedRank::Normal)
        } else if !self.idle.is_empty() {
            Some(SchedRank::Idle)
        } else {
            None
        }
    }

    pub fn has_higher_than(&self, rank: SchedRank) -> bool {
        self.highest_rank().is_some_and(|highest| highest > rank)
    }

    pub fn has_at_or_above(&self, rank: SchedRank) -> bool {
        self.highest_rank().is_some_and(|highest| highest >= rank)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.deadline
            .iter()
            .chain(
                self.rt[..self.rt_end()]
                    .iter()
                    .rev()
                    .flat_map(VecDeque::iter),
            )
            .chain(&self.normal)
            .chain(&self.idle)
    }

    /// 迭代期间必须保持策略和优先级。调度参数通过 update_by_pid 更新。
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        let rt_end = self.rt_end();
        self.deadline
            .iter_mut()
            .chain(
                self.rt[..rt_end]
                    .iter_mut()
                    .rev()
                    .flat_map(VecDeque::iter_mut),
            )
            .chain(&mut self.normal)
            .chain(&mut self.idle)
    }

    fn position(&self, mut pred: impl FnMut(&T) -> bool) -> Option<(SchedRank, usize)> {
        [(SchedRank::Deadline, &self.deadline)]
            .into_iter()
            .chain(
                (1..self.rt_end())
                    .rev()
                    .map(|priority| (SchedRank::Realtime(priority as u8), &self.rt[priority])),
            )
            .chain([
                (SchedRank::Normal, &self.normal),
                (SchedRank::Idle, &self.idle),
            ])
            .find_map(|(rank, bucket)| bucket.iter().position(&mut pred).map(|index| (rank, index)))
    }

    pub fn remove_where(&mut self, pred: impl FnMut(&T) -> bool) -> Option<T> {
        let (rank, index) = self.position(pred)?;
        let item = self.bucket(rank).remove(index);
        self.removed(rank);
        item
    }

    pub fn update_by_pid(&mut self, pid: usize, f: impl FnOnce(&mut T)) -> bool {
        let Some((rank, index)) = self.position(|item| item.pid() == pid) else {
            return false;
        };
        let mut item = self.bucket(rank).remove(index).unwrap();
        self.removed(rank);
        let policy = item.sched_policy();
        f(&mut item);
        if item.sched_class() == rank && item.sched_policy() == policy {
            self.bucket(rank).insert(index, item);
            self.pushed(rank);
        } else {
            self.push_back(item);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    struct Entity(usize, i32, i32, bool);

    impl SchedEntity for Entity {
        fn pid(&self) -> usize {
            self.0
        }

        fn sched_class(&self) -> SchedRank {
            SchedRank::from_policy(self.1, self.2)
        }

        fn sched_policy(&self) -> i32 {
            self.1
        }
    }

    fn entity(pid: usize, policy: i32, priority: i32) -> Entity {
        Entity(pid, policy, priority, false)
    }

    fn pids(queue: &RunQueue<Entity>) -> Vec<usize> {
        queue.iter().map(Entity::pid).collect()
    }

    #[test]
    fn pops_in_strict_priority_order() {
        let mut queue = RunQueue::new();
        queue.push_back(entity(0, SCHED_IDLE, 0));
        queue.push_back(entity(100, SCHED_BATCH, 0));
        for priority in 1..=99 {
            queue.push_back(entity(priority as usize, SCHED_RR, priority));
        }
        queue.push_back(entity(101, SCHED_DEADLINE, 0));
        assert_eq!(queue.len(), 102);
        assert_eq!(queue.pop_front().unwrap().pid(), 101);
        for priority in (1..=99).rev() {
            assert_eq!(queue.highest_rank(), Some(SchedRank::Realtime(priority)));
            assert_eq!(queue.pop_front().unwrap().pid(), usize::from(priority));
        }
        assert_eq!(queue.pop_front().unwrap().pid(), 100);
        assert_eq!(queue.pop_front().unwrap().pid(), 0);
        assert!(queue.is_empty());
        assert!(queue.pop_front().is_none());
    }

    #[test]
    fn fifo_and_rr_share_a_bucket() {
        let mut queue = RunQueue::new();
        queue.push_back(entity(1, SCHED_RR, 20));
        queue.push_back(entity(2, SCHED_FIFO, 20));
        queue.push_back(entity(3, SCHED_RR, 20));
        assert_eq!(pids(&queue), [1, 2, 3]);
        assert!(queue.has_at_or_above(SchedRank::Realtime(20)));
        assert!(!queue.has_higher_than(SchedRank::Realtime(20)));
    }

    #[test]
    fn preempted_task_returns_to_head() {
        let mut queue = RunQueue::new();
        queue.push_back(entity(1, SCHED_FIFO, 20));
        queue.push_back(entity(2, SCHED_RR, 20));
        let running = queue.pop_front().unwrap();
        queue.push_back(entity(3, SCHED_FIFO, 30));
        queue.push_front(running);
        assert_eq!(pids(&queue), [3, 1, 2]);
    }

    #[test]
    fn priority_updates_move_tasks_and_clear_bitmap() {
        let mut queue = RunQueue::new();
        queue.push_back(entity(1, SCHED_FIFO, 99));
        queue.push_back(entity(2, SCHED_NORMAL, 0));
        assert!(queue.update_by_pid(2, |item| {
            item.1 = SCHED_RR;
            item.2 = 20;
        }));
        assert!(queue.update_by_pid(1, |item| item.2 = 20));
        assert_eq!(queue.rt_bitmap, 1 << 20);
        assert_eq!(pids(&queue), [2, 1]);
        for pid in [2, 1] {
            assert!(queue.update_by_pid(pid, |item| {
                item.1 = SCHED_IDLE;
                item.2 = 0;
            }));
        }
        assert_eq!(queue.rt_bitmap, 0);
        assert_eq!(queue.len(), 2);
        assert_eq!(pids(&queue), [2, 1]);
    }

    #[test]
    fn reset_only_keeps_position_but_policy_change_joins_tail() {
        let mut queue = RunQueue::new();
        queue.push_back(entity(1, SCHED_FIFO, 25));
        queue.push_back(entity(2, SCHED_FIFO, 25));
        assert!(queue.update_by_pid(1, |item| item.3 = true));
        assert_eq!(pids(&queue), [1, 2]);
        assert!(queue.iter().next().unwrap().3);
        assert!(queue.update_by_pid(1, |item| item.1 = SCHED_RR));
        assert_eq!(pids(&queue), [2, 1]);
        assert!(!queue.update_by_pid(3, |_| panic!("missing task")));
    }

    #[test]
    fn remove_clears_only_the_last_task_bit() {
        let mut queue = RunQueue::new();
        queue.push_back(entity(1, SCHED_RR, 1));
        queue.push_back(entity(2, SCHED_RR, 20));
        queue.push_back(entity(3, SCHED_FIFO, 20));
        assert!(queue.remove_where(|item| item.pid() == 4).is_none());
        assert_eq!(queue.remove_where(|item| item.pid() == 3).unwrap().pid(), 3);
        assert_eq!(queue.rt_bitmap, (1 << 20) | (1 << 1));
        assert_eq!(queue.remove_where(|item| item.pid() == 2).unwrap().pid(), 2);
        assert_eq!(queue.rt_bitmap, 1 << 1);
        assert_eq!(queue.len(), 1);
    }
}
