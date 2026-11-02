//! 兜底候选排序器：按 `score` 降序排列同一编码下的候选。
//!
//! 仅用于没有方案级排序需求的场景；分层排序（用户词 > 整句 > 前缀）由
//! `sort_candidates` 负责，因此这里不需要 `code`，也不引入上下文依赖。

use crate::CandidateRanker;
use black_hole_shared::Candidate;
use std::cmp::Reverse;

/// 按 `score` 降序排序的兜底排序器
#[derive(Default)]
pub struct SimpleRanker;

impl SimpleRanker {
    pub fn new() -> Self {
        Self
    }
}

impl CandidateRanker for SimpleRanker {
    fn rank(&self, _code: &str, candidates: &mut [Candidate]) {
        candidates.sort_by_key(|b| Reverse(b.score));
    }
}
