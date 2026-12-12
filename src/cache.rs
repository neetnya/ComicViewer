use std::collections::HashMap;
use std::hash::Hash;

struct Node<K, V> {
    key: K,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

/// 确定性字节预算侵入式双向链表 LRU 缓存：
/// - `get` 单次 HashMap 查表、零键克隆、O(1) 提升到 MRU 表头；
/// - `insert` / `remove` / 淘汰全 O(1)，无定时压缩停顿；
/// - 超出字节预算的瞬间立刻 drop 释放内存或 GPU 纹理。
pub struct ByteLruCache<K, V> {
    max_bytes: usize,
    current_bytes: usize,
    map: HashMap<K, usize>,
    nodes: Vec<Option<Node<K, V>>>,
    free_list: Vec<usize>,
    head: Option<usize>, // MRU（最近使用）
    tail: Option<usize>, // LRU（最久未使用）
}

impl<K: Eq + Hash + Clone, V> ByteLruCache<K, V> {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            current_bytes: 0,
            map: HashMap::new(),
            nodes: Vec::new(),
            free_list: Vec::new(),
            head: None,
            tail: None,
        }
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    /// 只读查询（不修改 LRU 访问顺序），便于渲染阶段在不可变借用下查询元数据。
    pub fn peek(&self, key: &K) -> Option<&V> {
        let idx = *self.map.get(key)?;
        self.nodes.get(idx)?.as_ref().map(|n| &n.value)
    }

    /// O(1) 查询并将条目移动到 MRU 表头，零键克隆。
    pub fn get(&mut self, key: &K) -> Option<&V> {
        let idx = *self.map.get(key)?;
        self.move_to_front(idx);
        self.nodes.get(idx)?.as_ref().map(|n| &n.value)
    }

    pub fn insert(&mut self, key: K, value: V, bytes: usize) {
        if let Some(&existing_idx) = self.map.get(&key) {
            self.unlink(existing_idx);
            if let Some(node) = self.nodes[existing_idx].as_mut() {
                self.current_bytes = self.current_bytes.saturating_sub(node.bytes);
                node.value = value;
                node.bytes = bytes;
            }
            // 先按新大小腾出预算再重新链接到表头
            while self.current_bytes.saturating_add(bytes) > self.max_bytes && self.tail.is_some() {
                if !self.evict_lru() {
                    break;
                }
            }
            self.current_bytes = self.current_bytes.saturating_add(bytes);
            self.push_front(existing_idx);
            return;
        }

        while self.current_bytes.saturating_add(bytes) > self.max_bytes && !self.map.is_empty() {
            if !self.evict_lru() {
                break;
            }
        }

        let idx = if let Some(free_idx) = self.free_list.pop() {
            self.nodes[free_idx] = Some(Node {
                key: key.clone(),
                value,
                bytes,
                prev: None,
                next: None,
            });
            free_idx
        } else {
            let new_idx = self.nodes.len();
            self.nodes.push(Some(Node {
                key: key.clone(),
                value,
                bytes,
                prev: None,
                next: None,
            }));
            new_idx
        };

        self.map.insert(key, idx);
        self.current_bytes = self.current_bytes.saturating_add(bytes);
        self.push_front(idx);
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let idx = self.map.remove(key)?;
        self.unlink(idx);
        let node = self.nodes[idx].take()?;
        self.current_bytes = self.current_bytes.saturating_sub(node.bytes);
        self.free_list.push(idx);
        Some(node.value)
    }

    /// 移除所有满足条件的条目（例如删除图片后清理该路径对应的全部多分辨率缓存）。
    pub fn remove_matching(&mut self, mut pred: impl FnMut(&K) -> bool) {
        let keys: Vec<K> = self
            .map
            .keys()
            .filter(|k| pred(k))
            .cloned()
            .collect();
        for k in keys {
            let _ = self.remove(&k);
        }
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free_list.clear();
        self.head = None;
        self.tail = None;
        self.current_bytes = 0;
    }

    #[allow(dead_code)]
    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    fn evict_lru(&mut self) -> bool {
        let Some(lru_idx) = self.tail else {
            return false;
        };
        self.unlink(lru_idx);
        if let Some(node) = self.nodes[lru_idx].take() {
            self.map.remove(&node.key);
            self.current_bytes = self.current_bytes.saturating_sub(node.bytes);
            self.free_list.push(lru_idx);
            true
        } else {
            false
        }
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(head_node) = self.nodes[h].as_mut() {
                head_node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = match self.nodes[idx].as_ref() {
            Some(n) => (n.prev, n.next),
            None => return,
        };

        if let Some(p) = prev {
            if let Some(pn) = self.nodes[p].as_mut() {
                pn.next = next;
            }
        } else if self.head == Some(idx) {
            self.head = next;
        }

        if let Some(n) = next {
            if let Some(nn) = self.nodes[n].as_mut() {
                nn.prev = prev;
            }
        } else if self.tail == Some(idx) {
            self.tail = prev;
        }

        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = None;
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

        // 原地更新 "a" 为 70 字节 -> 应淘汰 "c"
        cache.insert("a", vec![9u8; 70], 70);
        assert!(cache.contains_key(&"a"));
        assert!(!cache.contains_key(&"c"));
        assert_eq!(cache.current_bytes(), 70);

        cache.remove_matching(|k| *k == "a");
        assert_eq!(cache.current_bytes(), 0);
        assert!(!cache.contains_key(&"a"));
    }
}
