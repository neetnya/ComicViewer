use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// 确定性字节预算 LRU 缓存（无 GC 延迟，超出字节预算的瞬间立刻按最近最少使用淘汰并释放资源）。
/// 同时用于 CPU 解码图像缓存与 GPU Direct2D 位图显存缓存。
pub struct ByteLruCache<K, V> {
    max_bytes: usize,
    current_bytes: usize,
    entries: HashMap<K, (V, usize, u64)>,
    order: VecDeque<(K, u64)>,
    tick: u64,
}

impl<K: Eq + Hash + Clone, V> ByteLruCache<K, V> {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
            tick: 0,
        }
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    /// 只读查询（不修改 LRU 访问顺序），便于渲染阶段在不可变借用下查询元数据。
    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(v, _, _)| v)
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.2 = t;
        }
        self.order.push_back((key.clone(), t));
        self.compact_order_if_needed();
        self.entries.get(key).map(|e| &e.0)
    }

    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some((_, old_bytes, _)) = self.entries.remove(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(old_bytes);
        }

        // 先淘汰至预算内（允许单张超大图临时放行，避免缓存完全失效）
        while self.current_bytes.saturating_add(bytes) > self.max_bytes && !self.entries.is_empty()
        {
            if !self.evict_one() {
                break;
            }
        }

        self.tick = self.tick.wrapping_add(1);
        let t = self.tick;
        self.current_bytes = self.current_bytes.saturating_add(bytes);
        self.entries.insert(key.clone(), (value, bytes, t));
        self.order.push_back((key, t));
        self.compact_order_if_needed();
    }

    #[allow(dead_code)]
    pub fn remove(&mut self, key: &K) -> Option<V> {
        if let Some((val, bytes, _)) = self.entries.remove(key) {
            self.current_bytes = self.current_bytes.saturating_sub(bytes);
            Some(val)
        } else {
            None
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.current_bytes = 0;
    }

    #[allow(dead_code)]
    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    fn evict_one(&mut self) -> bool {
        while let Some((k, stamp)) = self.order.pop_front() {
            let is_live = self
                .entries
                .get(&k)
                .map(|(_, _, s)| *s == stamp)
                .unwrap_or(false);
            if is_live {
                if let Some((_, bytes, _)) = self.entries.remove(&k) {
                    self.current_bytes = self.current_bytes.saturating_sub(bytes);
                }
                return true;
            }
        }
        false
    }

    fn compact_order_if_needed(&mut self) {
        if self.order.len() > self.entries.len().saturating_mul(4).max(128) {
            let mut live: Vec<(K, u64)> = self
                .entries
                .iter()
                .map(|(k, (_, _, s))| (k.clone(), *s))
                .collect();
            live.sort_by_key(|(_, s)| *s);
            self.order = VecDeque::from(live);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_least_recently_used_by_byte_budget() {
        let mut cache = ByteLruCache::new(100);
        cache.insert("a", vec![1u8; 40], 40);
        cache.insert("b", vec![2u8; 40], 40);
        assert_eq!(cache.current_bytes(), 80);

        // 访问 "a" 刷新热度，使 "b" 成为最久未使用
        assert_eq!(cache.get(&"a").map(|v| v[0]), Some(1));
        assert_eq!(cache.peek(&"b").map(|v| v[0]), Some(2));

        // 插入 40 字节超出 100 字节预算 -> 应淘汰 "b"，保留 "a" 和 "c"
        cache.insert("c", vec![3u8; 40], 40);
        assert!(cache.contains_key(&"a"));
        assert!(!cache.contains_key(&"b"));
        assert!(cache.contains_key(&"c"));
        assert_eq!(cache.current_bytes(), 80);

        assert!(cache.remove(&"a").is_some());
        assert_eq!(cache.current_bytes(), 40);
        cache.clear();
        assert_eq!(cache.current_bytes(), 0);
    }
}
