//! 音节切分 DAG：把同一串拼音的多种合法切分合并成一张按字节位置索引的图。
//!
//! 节点是字节偏移、边是「起点 → 终点 + 音节」，不同切分因此共享公共前缀；
//! 解码时按位置遍历就能枚举全部切分，无需为每条路径保存完整拷贝。

use rustc_hash::FxHashSet;

/// 按字节位置索引的音节切分有向无环图（DAG）
#[derive(Debug, Clone)]
pub struct SyllableGraph {
    /// edges[i] 表示从字节位置 i 出发的所有 (end_pos, syllable) 边
    edges: Vec<Vec<(usize, String)>>,
    /// 输入字符串的总字节长度
    total_len: usize,
}

impl SyllableGraph {
    /// 从多种切分结果构建音节图（合并去重，形成完整 DAG）
    pub fn from_segmentations(segmentations: &[Vec<String>]) -> Self {
        if segmentations.is_empty() {
            return Self {
                edges: Vec::new(),
                total_len: 0,
            };
        }

        // 计算输入总长度（所有切分路径拼接后长度应相同）
        let total_len = segmentations
            .first()
            .map_or(0, |seg| seg.iter().map(String::len).sum());

        let mut edges: Vec<Vec<(usize, String)>> = vec![Vec::new(); total_len + 1];
        let mut seen: FxHashSet<(usize, usize)> = FxHashSet::default();

        for seg in segmentations {
            let mut pos = 0;
            for syllable in seg {
                let start = pos;
                let end = pos + syllable.len();
                if seen.insert((start, end)) {
                    edges[start].push((end, syllable.clone()));
                }
                pos = end;
            }
        }

        Self { edges, total_len }
    }

    /// 从单条切分路径构建图（用于增量切分场景）
    pub fn from_single_segmentation(syllables: &[String]) -> Self {
        Self::from_segmentations(&[syllables.to_vec()])
    }

    pub fn edges_from(&self, pos: usize) -> &[(usize, String)] {
        self.edges.get(pos).map_or(&[], Vec::as_slice)
    }

    pub fn total_len(&self) -> usize {
        self.total_len
    }

    /// 返回从 `start` 到终点的任意一条有效路径，无路径时返回 `None`。
    ///
    /// DFS 命中即返回：调用方只需一条可用于增量补全的切分，不要求最优。
    pub fn find_path_from(&self, start: usize) -> Option<Vec<String>> {
        if start > self.total_len {
            return None;
        }
        if start == self.total_len {
            return Some(Vec::new());
        }
        let mut current = Vec::new();
        let mut result = None;
        self.dfs_from(start, &mut current, &mut result);
        result
    }

    fn dfs_from(&self, pos: usize, current: &mut Vec<String>, result: &mut Option<Vec<String>>) {
        if result.is_some() {
            return;
        }
        if pos == self.total_len {
            *result = Some(current.clone());
            return;
        }
        if pos > self.total_len {
            return;
        }
        for (end, syllable) in &self.edges[pos] {
            current.push(syllable.clone());
            self.dfs_from(*end, current, result);
            current.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_single_path() {
        let seg = vec!["zhong".to_string(), "guo".to_string(), "ren".to_string()];
        let graph = SyllableGraph::from_single_segmentation(&seg);

        assert_eq!(graph.total_len(), 11);
        assert_eq!(graph.edges_from(0), &[(5, "zhong".to_string())]);
        assert_eq!(graph.edges_from(5), &[(8, "guo".to_string())]);
        assert_eq!(graph.edges_from(8), &[(11, "ren".to_string())]);
    }

    #[test]
    fn test_multiple_paths() {
        // 模拟 "zhongguoren" 的两种切分：
        // zhong-guo-ren 和 zhong-gu-o-ren（后者不合法但用于测试合并）
        let segs = vec![
            vec!["zhong".to_string(), "guo".to_string(), "ren".to_string()],
            vec![
                "zhong".to_string(),
                "gu".to_string(),
                "o".to_string(),
                "ren".to_string(),
            ],
        ];
        let graph = SyllableGraph::from_segmentations(&segs);

        assert_eq!(graph.total_len(), 11);

        // 位置 0 应该只有 "zhong"
        let edges_0 = graph.edges_from(0);
        assert_eq!(edges_0.len(), 1);
        assert_eq!(edges_0[0], (5, "zhong".to_string()));

        // 位置 5 应该有 "guo" 和 "gu"
        let edges_5 = graph.edges_from(5);
        assert_eq!(edges_5.len(), 2);
    }

    #[test]
    fn test_empty_segmentations() {
        let graph = SyllableGraph::from_segmentations(&[]);
        assert_eq!(graph.total_len(), 0);
    }

    #[test]
    fn test_find_path_from() {
        let seg = vec!["zhong".to_string(), "guo".to_string(), "ren".to_string()];
        let graph = SyllableGraph::from_single_segmentation(&seg);

        assert_eq!(
            graph.find_path_from(0),
            Some(vec![
                "zhong".to_string(),
                "guo".to_string(),
                "ren".to_string()
            ])
        );
        assert_eq!(
            graph.find_path_from(5),
            Some(vec!["guo".to_string(), "ren".to_string()])
        );
        assert_eq!(graph.find_path_from(8), Some(vec!["ren".to_string()]));
        assert_eq!(graph.find_path_from(11), Some(Vec::<String>::new()));
        assert_eq!(graph.find_path_from(100), None);
    }

    #[test]
    fn test_find_path_from_multiple() {
        let segs = vec![
            vec!["zhong".to_string(), "guo".to_string(), "ren".to_string()],
            vec![
                "zhong".to_string(),
                "gu".to_string(),
                "o".to_string(),
                "ren".to_string(),
            ],
        ];
        let graph = SyllableGraph::from_segmentations(&segs);

        let path = graph.find_path_from(5);
        assert!(path.is_some());
        let path = path.unwrap();
        // 应该返回从位置 5 开始的某条有效路径
        assert!(
            path == vec!["guo", "ren"] || path == vec!["gu", "o", "ren"],
            "unexpected path: {:?}",
            path
        );
    }
}
