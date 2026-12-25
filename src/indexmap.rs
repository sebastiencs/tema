use std::marker::PhantomData;

use crate::{
    object::Object,
    state::{ObjectId, State},
};

#[derive(Debug)]
enum ValueOrEmpty<V> {
    Value(V),
    Empty { next_empty: Option<u32> },
}

pub trait IndexMapKey: Copy {
    fn from_parts(index: u32, generation: u32) -> Self;
    fn index(self) -> u32;
    fn generation(self) -> u32;
}

#[derive(Debug)]
struct Slot<V> {
    generation: u32,
    value: ValueOrEmpty<V>,
}

pub struct IndexMap<K, V> {
    map: Vec<Slot<V>>,
    next_empty: Option<u32>,
    _phantom: PhantomData<K>,
}

impl<K, V> std::ops::Index<K> for IndexMap<K, V>
where
    K: IndexMapKey,
{
    type Output = V;

    fn index(&self, index: K) -> &Self::Output {
        self.get(index)
    }
}

impl<K, V> std::ops::IndexMut<K> for IndexMap<K, V>
where
    K: IndexMapKey,
{
    fn index_mut(&mut self, index: K) -> &mut Self::Output {
        self.get_mut(index)
    }
}

impl<K, V> std::fmt::Debug for IndexMap<K, V>
where
    K: IndexMapKey + std::fmt::Debug,
    V: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let map = self.map.iter().enumerate().map(|(index, slot)| {
            let key = K::from_parts(index.try_into().unwrap(), slot.generation);
            (key, &slot.value)
        });

        f.debug_map().entries(map).finish()
    }
}

impl<K, V> Default for IndexMap<K, V> {
    fn default() -> Self {
        Self {
            map: Vec::with_capacity(128),
            next_empty: None,
            _phantom: Default::default(),
        }
    }
}

impl<K, V> IndexMap<K, V>
where
    K: IndexMapKey,
{
    fn key_for_slot(index: usize, generation: u32) -> K {
        K::from_parts(index.try_into().unwrap(), generation)
    }

    fn slot_ref(&self, key: K) -> Option<&Slot<V>> {
        let slot = self.map.get(key.index() as usize)?;
        (slot.generation == key.generation()).then_some(slot)
    }

    fn slot_mut(&mut self, key: K) -> Option<&mut Slot<V>> {
        let slot = self.map.get_mut(key.index() as usize)?;
        (slot.generation == key.generation()).then_some(slot)
    }

    pub fn insert(&mut self, value: V) -> K {
        let empty_index = match self.next_empty {
            Some(empty) => empty,
            None => {
                let length = self.map.len();
                self.map
                    .push(Slot { generation: 0, value: ValueOrEmpty::Value(value) });
                return Self::key_for_slot(length, 0);
            }
        };

        let slot = self.map.get_mut(empty_index as usize).unwrap();
        let next_empty = match &slot.value {
            ValueOrEmpty::Empty { next_empty } => *next_empty,
            _ => panic!("invalid state"),
        };
        slot.generation = slot.generation.wrapping_add(1);
        let generation = slot.generation;
        slot.value = ValueOrEmpty::Value(value);

        self.next_empty = next_empty;

        Self::key_for_slot(empty_index as usize, generation)
    }

    pub fn iter(&self) -> impl Iterator<Item = (K, &V)> {
        self.map.iter().enumerate().filter_map(|(index, slot)| {
            let key = Self::key_for_slot(index, slot.generation);
            let value = match &slot.value {
                ValueOrEmpty::Value(value) => value,
                ValueOrEmpty::Empty { .. } => return None,
            };
            Some((key, value))
        })
    }
}

impl<K, V> IndexMap<K, V>
where
    K: IndexMapKey,
{
    pub fn remove(&mut self, key: K) -> Option<V> {
        let index = key.index() as usize;
        let next_empty = self.next_empty;
        let slot = self.slot_mut(key)?;
        if matches!(slot.value, ValueOrEmpty::Empty { .. }) {
            return None;
        }
        let ValueOrEmpty::Value(value) =
            std::mem::replace(&mut slot.value, ValueOrEmpty::Empty { next_empty })
        else {
            unreachable!()
        };
        self.next_empty = Some(index as u32);
        Some(value)
    }

    pub fn get(&self, key: K) -> &V {
        self.try_get(key).expect("invalid key")
    }

    pub fn try_get(&self, key: K) -> Option<&V> {
        match &self.slot_ref(key)?.value {
            ValueOrEmpty::Value(value) => Some(value),
            ValueOrEmpty::Empty { .. } => None,
        }
    }

    pub fn get_mut(&mut self, key: K) -> &mut V {
        self.try_get_mut(key).expect("invalid key")
    }

    pub fn try_get_mut(&mut self, key: K) -> Option<&mut V> {
        match &mut self.slot_mut(key)?.value {
            ValueOrEmpty::Value(value) => Some(value),
            ValueOrEmpty::Empty { .. } => None,
        }
    }

    /// Safely borrows `N` distinct live entries mutably at once.
    ///
    /// Returns `None` if any key is out of bounds, stale (generation mismatch),
    /// empty, or duplicates another key's slot index.
    pub(crate) fn get_disjoint_mut<const N: usize>(&mut self, keys: [K; N]) -> Option<[&mut V; N]> {
        let mut indices = [0usize; N];
        for (i, &key) in keys.iter().enumerate() {
            let idx = key.index() as usize;
            let slot = self.map.get(idx)?;
            if slot.generation != key.generation() {
                return None;
            }
            match &slot.value {
                ValueOrEmpty::Value(_) => {}
                ValueOrEmpty::Empty { .. } => return None,
            }
            indices[i] = idx;
        }
        let slots = self.map.get_disjoint_mut(indices).ok()?;
        Some(slots.map(|slot| match &mut slot.value {
            ValueOrEmpty::Value(v) => v,
            _ => unreachable!("slot validated as Value above"),
        }))
    }

    pub fn contains(&self, key: K) -> bool {
        matches!(self.slot_ref(key).map(|slot| &slot.value), Some(ValueOrEmpty::Value(_)))
    }
}

pub trait DisjointObjectKeys: Sized {
    type Output<'a>;

    fn try_refs_mut<'a>(self, state: &'a mut State) -> Option<Self::Output<'a>>;
}

macro_rules! impl_disjoint_object_keys {
    ($($name:ident : $key:ident),+ $(,)?) => {
        impl<$($key: crate::object::IdToObject),+> DisjointObjectKeys
            for ($(crate::clients::Resolved<$key>,)+)
        {
            type Output<'a> = ($(&'a mut $key::Object,)+);

            fn try_refs_mut<'a>(self, state: &'a mut State) -> Option<Self::Output<'a>> {
                let ($($name,)+) = self;
                let [$($name,)+] = state.objects.get_disjoint_mut([$($name.object_id(),)+])?;
                Some(($($name.downcast_mut::<$key::Object>()?,)+))
            }
        }
    };
}

impl_disjoint_object_keys!(a: A, b: B);
impl_disjoint_object_keys!(a: A, b: B, c: C);
impl_disjoint_object_keys!(a: A, b: B, c: C, d: D);

impl IndexMap<ObjectId, Box<dyn Object>> {
    pub fn try_ref_object<T: Object>(&self, key: ObjectId) -> Option<&T> {
        self.try_get(key)
            .and_then(|object| object.downcast_ref::<T>())
    }

    pub fn try_ref_object_mut<T: Object>(&mut self, key: ObjectId) -> Option<&mut T> {
        self.try_get_mut(key)
            .and_then(|object| object.downcast_mut::<T>())
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            clients::{ClientId, Resolved},
            object::{IdToObject, ObjectWithId},
            protocol_generated::WaylandId,
        },
    };

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct TestKey {
        index: u32,
        generation: u32,
    }

    impl IndexMapKey for TestKey {
        fn from_parts(index: u32, generation: u32) -> Self {
            Self { index, generation }
        }

        fn index(self) -> u32 {
            self.index
        }

        fn generation(self) -> u32 {
            self.generation
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct TestObjAId(WaylandId);
    impl From<WaylandId> for TestObjAId {
        fn from(id: WaylandId) -> Self {
            Self(id)
        }
    }
    impl From<TestObjAId> for WaylandId {
        fn from(id: TestObjAId) -> Self {
            id.0
        }
    }
    impl IdToObject for TestObjAId {
        type Object = TestObjA;
    }

    struct TestObjA(u32);
    impl Object for TestObjA {}
    impl ObjectWithId for TestObjA {
        type Id = TestObjAId;
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct TestObjBId(WaylandId);
    impl From<WaylandId> for TestObjBId {
        fn from(id: WaylandId) -> Self {
            Self(id)
        }
    }
    impl From<TestObjBId> for WaylandId {
        fn from(id: TestObjBId) -> Self {
            id.0
        }
    }
    impl IdToObject for TestObjBId {
        type Object = TestObjB;
    }

    struct TestObjB(i32);
    impl Object for TestObjB {}
    impl ObjectWithId for TestObjB {
        type Id = TestObjBId;
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct TestObjCId(WaylandId);
    impl From<WaylandId> for TestObjCId {
        fn from(id: WaylandId) -> Self {
            Self(id)
        }
    }
    impl From<TestObjCId> for WaylandId {
        fn from(id: TestObjCId) -> Self {
            id.0
        }
    }
    impl IdToObject for TestObjCId {
        type Object = TestObjC;
    }

    struct TestObjC(bool);
    impl Object for TestObjC {}
    impl ObjectWithId for TestObjC {
        type Id = TestObjCId;
    }

    #[test]
    fn get_disjoint_mut_mutates_distinct_live_entries() {
        let mut map = IndexMap::<TestKey, u32>::default();
        let k1 = map.insert(10);
        let k2 = map.insert(20);
        let k3 = map.insert(30);

        let [v1, v2, v3] = map.get_disjoint_mut([k1, k2, k3]).unwrap();
        *v1 += 1;
        *v2 += 2;
        *v3 += 3;

        assert_eq!(map[k1], 11);
        assert_eq!(map[k2], 22);
        assert_eq!(map[k3], 33);
    }

    #[test]
    fn get_disjoint_mut_rejects_duplicate_key() {
        let mut map = IndexMap::<TestKey, u32>::default();
        let k1 = map.insert(10);
        let k2 = map.insert(20);

        assert!(map.get_disjoint_mut([k1, k1]).is_none());
        assert!(map.get_disjoint_mut([k1, k2, k1]).is_none());
    }

    #[test]
    fn get_disjoint_mut_rejects_missing_empty_and_stale_keys() {
        let mut map = IndexMap::<TestKey, u32>::default();
        let k_live = map.insert(1);
        let k_empty = map.insert(2);
        let k_stale = map.insert(3);

        assert_eq!(map.remove(k_empty), Some(2));
        assert_eq!(map.remove(k_stale), Some(3));
        // Reusing k_stale's slot bumps its generation, making k_stale stale.
        let k_reused = map.insert(30);
        assert_eq!(k_reused.index(), k_stale.index());
        assert_ne!(k_reused.generation(), k_stale.generation());

        let missing = TestKey::from_parts(999, 0);
        assert!(map.get_disjoint_mut([k_live, missing]).is_none());
        assert!(map.get_disjoint_mut([k_live, k_empty]).is_none());
        assert!(map.get_disjoint_mut([k_live, k_stale]).is_none());
    }

    #[test]
    fn remove_is_idempotent_and_preserves_freelist() {
        let mut map = IndexMap::<TestKey, u32>::default();
        let k1 = map.insert(10);
        let k2 = map.insert(20);

        assert_eq!(map.remove(k1), Some(10));
        // Double-removing the same key must return None and leave the freelist intact.
        assert_eq!(map.remove(k1), None);

        let k_reused = map.insert(30);
        assert_eq!(k_reused.index(), k1.index());
        assert_ne!(k_reused.generation(), k1.generation());
        assert_eq!(map.try_get(k1), None);
        assert_eq!(map.get(k_reused), &30);
        assert_eq!(map.get(k2), &20);

        assert_eq!(map.remove(k2), Some(20));
        assert_eq!(map.remove(k2), None);
        let k_reused_2 = map.insert(40);
        assert_eq!(k_reused_2.index(), k2.index());
        assert_ne!(k_reused_2.generation(), k2.generation());
        assert_eq!(map.get(k_reused_2), &40);
        assert_eq!(map.get(k_reused), &30);
    }

    #[test]
    fn try_ref_object_downcasts_and_rejects_wrong_type() {
        let mut map = IndexMap::<ObjectId, Box<dyn Object>>::default();
        let a_id = map.insert(Box::new(TestObjA(10)));
        let b_id = map.insert(Box::new(TestObjB(-5)));
        let missing_id = ObjectId::from_parts(999, 0);

        assert_eq!(map.try_ref_object::<TestObjA>(a_id).unwrap().0, 10);
        assert!(map.try_ref_object::<TestObjB>(a_id).is_none());
        assert!(map.try_ref_object::<TestObjA>(missing_id).is_none());

        map.try_ref_object_mut::<TestObjB>(b_id).unwrap().0 -= 3;
        assert_eq!(map.try_ref_object::<TestObjB>(b_id).unwrap().0, -8);
        assert!(map.try_ref_object_mut::<TestObjA>(b_id).is_none());
        assert!(map.try_ref_object_mut::<TestObjB>(missing_id).is_none());
    }

    #[test]
    fn try_refs_mut_downcasts_tuples_and_rejects_duplicates_or_mismatches() {
        let mut state = crate::test_support::state_for_tests();
        let client_id = ClientId::from_raw(1);
        let a1_oid = state.objects.insert(Box::new(TestObjA(10)));
        let a2_oid = state.objects.insert(Box::new(TestObjA(20)));
        let b1_oid = state.objects.insert(Box::new(TestObjB(-5)));
        let c1_oid = state.objects.insert(Box::new(TestObjC(false)));
        let missing_oid = ObjectId::from_parts(999, 0);

        let a1 = Resolved::new(client_id, TestObjAId(WaylandId::from(1u32)), a1_oid);
        let a2 = Resolved::new(client_id, TestObjAId(WaylandId::from(2u32)), a2_oid);
        let b1 = Resolved::new(client_id, TestObjBId(WaylandId::from(3u32)), b1_oid);
        let c1 = Resolved::new(client_id, TestObjCId(WaylandId::from(4u32)), c1_oid);
        let wrong_type = Resolved::new(client_id, TestObjAId(WaylandId::from(5u32)), b1_oid);
        let missing = Resolved::new(client_id, TestObjAId(WaylandId::from(6u32)), missing_oid);

        let (ra, rb) = (a1, b1).try_refs_mut(&mut state).unwrap();
        ra.0 += 5;
        rb.0 -= 5;
        assert_eq!(state.objects.try_ref_object::<TestObjA>(a1_oid).unwrap().0, 15);
        assert_eq!(state.objects.try_ref_object::<TestObjB>(b1_oid).unwrap().0, -10);

        let (ra, rb, rc) = (a1, b1, c1).try_refs_mut(&mut state).unwrap();
        ra.0 += 1;
        rb.0 -= 1;
        rc.0 = true;
        assert_eq!(state.objects.try_ref_object::<TestObjA>(a1_oid).unwrap().0, 16);
        assert_eq!(state.objects.try_ref_object::<TestObjB>(b1_oid).unwrap().0, -11);
        assert!(state.objects.try_ref_object::<TestObjC>(c1_oid).unwrap().0);

        let (ra1, ra2) = (a1, a2).try_refs_mut(&mut state).unwrap();
        ra1.0 += 1;
        ra2.0 += 2;
        assert_eq!(state.objects.try_ref_object::<TestObjA>(a1_oid).unwrap().0, 17);
        assert_eq!(state.objects.try_ref_object::<TestObjA>(a2_oid).unwrap().0, 22);

        let (ra1, ra2, rb, rc) = (a1, a2, b1, c1).try_refs_mut(&mut state).unwrap();
        ra1.0 += 3;
        ra2.0 += 4;
        rb.0 -= 2;
        rc.0 = false;
        assert_eq!(state.objects.try_ref_object::<TestObjA>(a1_oid).unwrap().0, 20);
        assert_eq!(state.objects.try_ref_object::<TestObjA>(a2_oid).unwrap().0, 26);
        assert_eq!(state.objects.try_ref_object::<TestObjB>(b1_oid).unwrap().0, -13);
        assert!(!state.objects.try_ref_object::<TestObjC>(c1_oid).unwrap().0);

        assert!((a1, a1).try_refs_mut(&mut state).is_none());
        assert!((a1, b1, a1).try_refs_mut(&mut state).is_none());
        assert!((a1, a2, b1, a1).try_refs_mut(&mut state).is_none());
        assert!((a1, wrong_type).try_refs_mut(&mut state).is_none());
        assert!((missing, b1).try_refs_mut(&mut state).is_none());
    }
}
