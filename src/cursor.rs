#[cfg(test)]
use std::collections::BTreeSet;
use std::{
    collections::BTreeMap,
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
};

use xcursor::{parser, CursorTheme};

use crate::{
    clients::{ClientId, Resolved},
    protocol_generated::WlSurfaceId,
    svg_cursor::{
        is_builtin_theme_name, render_builtin_cursor, CursorPalette, BUILTIN_CURSOR_THEME_NAME,
    },
};

const DEFAULT_ICON_NAMES: &[&str] = &["default", "left_ptr"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorImage {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub delay_msec: u32,
    content_fingerprint: u64,
    pub pixels_rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorImageContentKey {
    pub width: i32,
    pub height: i32,
    pub fingerprint: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorSurface {
    pub surface: Resolved<WlSurfaceId>,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorOwner {
    Client(ClientId),
    Compositor,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct NamedCursor {
    owner: CursorOwner,
    name: String,
    animation: NamedCursorAnimation,
    started_at_msec: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct NamedCursorAnimation {
    frames: Vec<CursorImage>,
    total_duration_msec: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CursorSource {
    Named(NamedCursor),
    Surface { cursor: CursorSurface },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorSourceRef<'a> {
    Named {
        owner_client_id: Option<ClientId>,
        name: &'a str,
        image: &'a CursorImage,
        next_frame_in_msec: Option<u32>,
    },
    Surface {
        cursor: &'a CursorSurface,
    },
}

#[derive(Debug)]
pub struct CursorState {
    source: Option<CursorSource>,
    theme_name: String,
    theme: Option<CursorTheme>,
    theme_size: u32,
    palette: CursorPalette,
    cache: BTreeMap<String, Option<NamedCursorAnimation>>,
    /// Animations loaded at a pixel size other than [`Self::theme_size`].
    sized_cache: BTreeMap<(String, u32), Option<NamedCursorAnimation>>,
    #[cfg(test)]
    blocked_icons: BTreeSet<String>,
}

impl Default for CursorState {
    fn default() -> Self {
        let theme_name =
            env::var("XCURSOR_THEME").unwrap_or_else(|_| BUILTIN_CURSOR_THEME_NAME.to_string());
        let theme_size = env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|size| *size > 0)
            .unwrap_or(24);
        Self::new(theme_name, theme_size)
    }
}

impl CursorState {
    pub fn new(theme_name: String, theme_size: u32) -> Self {
        let theme = (!is_builtin_theme_name(&theme_name)).then(|| CursorTheme::load(&theme_name));
        Self {
            source: None,
            theme_name,
            theme,
            theme_size,
            palette: CursorPalette::default(),
            cache: BTreeMap::new(),
            sized_cache: BTreeMap::new(),
            #[cfg(test)]
            blocked_icons: BTreeSet::new(),
        }
    }

    pub(crate) fn theme_size(&self) -> u32 {
        self.theme_size
    }

    pub fn source_at(&self, now_msec: u32) -> Option<CursorSourceRef<'_>> {
        match self.source.as_ref()? {
            CursorSource::Named(cursor) => {
                let (image, next_frame_in_msec) =
                    select_animation_frame(&cursor.animation, cursor.started_at_msec, now_msec)?;
                Some(CursorSourceRef::Named {
                    owner_client_id: cursor.owner.client_id(),
                    name: &cursor.name,
                    image,
                    next_frame_in_msec,
                })
            }
            CursorSource::Surface { cursor } => Some(CursorSourceRef::Surface { cursor }),
        }
    }

    pub fn source(&self) -> Option<CursorSourceRef<'_>> {
        self.source_at(crate::utils::monotonic_time_msec())
    }

    pub fn is_visible(&self) -> bool {
        self.source.is_some()
    }

    pub fn clear(&mut self) -> bool {
        if self.source.is_none() {
            return false;
        }
        self.source = None;
        true
    }

    pub fn clear_for_client(&mut self, client_id: ClientId) -> bool {
        if self.owner_client_id() != Some(client_id) {
            return false;
        }
        self.clear()
    }

    pub fn set_default_named_cursor(&mut self) -> bool {
        self.set_named_cursor_internal(CursorOwner::Compositor, DEFAULT_ICON_NAMES)
    }

    /// The first frame of `default`, or of `left_ptr` when `default` is absent.
    pub(crate) fn default_image(&mut self) -> Option<CursorImage> {
        if self.is_builtin_theme() {
            return DEFAULT_ICON_NAMES.iter().find_map(|name| {
                self.load_icon(name)
                    .and_then(|animation| animation.frames.into_iter().next())
            });
        }
        if let Some(image) = DEFAULT_ICON_NAMES.iter().find_map(|name| {
            self.load_xcursor_icon(name)
                .and_then(|animation| animation.frames.into_iter().next())
        }) {
            return Some(image);
        }
        DEFAULT_ICON_NAMES.iter().find_map(|name| {
            self.load_builtin_icon(name)
                .and_then(|animation| animation.frames.into_iter().next())
        })
    }

    /// The default cursor rendered nearest to `size`.
    ///
    /// A lookup at the theme size uses the shared cache. Any other size reads a
    /// cached frame of that pixel size, or the theme file, and leaves the cache
    /// that the compositor cursor uses in place.
    pub(crate) fn image_at(&mut self, size: u32) -> Option<CursorImage> {
        let size = size.max(1);
        if self.is_builtin_theme() {
            return DEFAULT_ICON_NAMES
                .iter()
                .find_map(|name| self.frame_at(name, size));
        }
        if let Some(image) = DEFAULT_ICON_NAMES
            .iter()
            .find_map(|name| self.xcursor_frame_at(name, size))
        {
            return Some(image);
        }
        DEFAULT_ICON_NAMES
            .iter()
            .find_map(|name| self.builtin_frame_at(name, size))
    }

    fn is_builtin_theme(&self) -> bool {
        is_builtin_theme_name(&self.theme_name)
    }

    fn is_icon_blocked(&self, icon_name: &str) -> bool {
        #[cfg(test)]
        {
            self.blocked_icons.contains(icon_name)
        }
        #[cfg(not(test))]
        {
            let _ = icon_name;
            false
        }
    }

    fn cached_exact_size_frame(&self, name: &str, size: u32) -> Option<Option<CursorImage>> {
        let cached = self.cache.get(name)?;
        match cached {
            None => Some(None),
            Some(animation) => {
                let pixels = i32::try_from(size).unwrap_or(i32::MAX);
                animation
                    .frames
                    .iter()
                    .find(|frame| frame.width == pixels && frame.height == pixels)
                    .cloned()
                    .map(Some)
            }
        }
    }

    fn frame_at(&mut self, name: &str, size: u32) -> Option<CursorImage> {
        if size == self.theme_size {
            return self
                .load_icon(name)
                .and_then(|animation| animation.frames.into_iter().next());
        }
        if let Some(cached) = self.cached_exact_size_frame(name, size) {
            return cached;
        }
        self.animation_at(name, size)
            .and_then(|animation| animation.frames.into_iter().next())
    }

    fn xcursor_frame_at(&mut self, name: &str, size: u32) -> Option<CursorImage> {
        if size == self.theme_size {
            return self
                .load_xcursor_icon(name)
                .and_then(|animation| animation.frames.into_iter().next());
        }
        if let Some(cached) = self.cached_exact_size_frame(name, size) {
            return cached;
        }
        self.load_xcursor_at_size(name, size)
            .and_then(|animation| animation.frames.into_iter().next())
    }

    fn builtin_frame_at(&mut self, name: &str, size: u32) -> Option<CursorImage> {
        if size == self.theme_size {
            return self
                .load_builtin_icon(name)
                .and_then(|animation| animation.frames.into_iter().next());
        }
        if let Some(Some(frame)) = self.cached_exact_size_frame(name, size) {
            return Some(frame);
        }
        self.load_builtin_at_size(name, size)
            .and_then(|animation| animation.frames.into_iter().next())
    }

    pub fn ensure_default_named_cursor(&mut self) -> bool {
        if matches!(
            self.source.as_ref(),
            Some(CursorSource::Named(NamedCursor { owner: CursorOwner::Compositor, .. }))
        ) {
            return false;
        }
        self.set_default_named_cursor()
    }

    pub fn set_theme(&mut self, theme_name: String, theme_size: u32) -> bool {
        self.set_theme_with_palette(theme_name, theme_size, self.palette)
    }

    pub fn set_theme_with_palette(
        &mut self,
        theme_name: String,
        theme_size: u32,
        palette: CursorPalette,
    ) -> bool {
        let theme_size = theme_size.max(1);
        if self.theme_name == theme_name && self.theme_size == theme_size && self.palette == palette
        {
            return false;
        }

        let restore_name = match self.source.as_ref() {
            Some(CursorSource::Named(cursor)) => Some((cursor.owner, cursor.name.clone())),
            _ => None,
        };

        self.theme = (!is_builtin_theme_name(&theme_name)).then(|| CursorTheme::load(&theme_name));
        self.theme_name = theme_name;
        self.theme_size = theme_size;
        self.palette = palette;
        self.cache.clear();
        self.sized_cache.clear();

        if let Some((owner, name)) = restore_name {
            if let Some(animation) = self.load_icon(&name) {
                let _ = self.install_named_cursor(owner, &name, animation);
            }
        }

        true
    }

    pub fn set_named_cursor(
        &mut self,
        owner_client_id: ClientId,
        icon_names: &[&'static str],
    ) -> bool {
        self.set_named_cursor_internal(CursorOwner::Client(owner_client_id), icon_names)
    }

    pub fn set_compositor_named_cursor(&mut self, icon_names: &[&'static str]) -> bool {
        self.set_named_cursor_internal(CursorOwner::Compositor, icon_names)
    }

    fn set_named_cursor_internal(
        &mut self,
        owner: CursorOwner,
        icon_names: &[&'static str],
    ) -> bool {
        let fallback = if icon_names == DEFAULT_ICON_NAMES {
            None
        } else {
            self.resolve_icon(DEFAULT_ICON_NAMES)
        };
        let Some((resolved_name, animation)) = self.resolve_icon(icon_names).or(fallback) else {
            return self.clear();
        };

        self.install_named_cursor(owner, resolved_name, animation)
    }

    pub fn set_surface_cursor(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        hotspot_x: i32,
        hotspot_y: i32,
    ) -> bool {
        let next =
            CursorSource::Surface { cursor: CursorSurface { surface, hotspot_x, hotspot_y } };
        let changed = self.source.as_ref() != Some(&next);
        if changed {
            self.source = Some(next);
        }
        changed
    }

    pub fn clear_surface(&mut self, surface: Resolved<WlSurfaceId>) -> bool {
        let Some(CursorSource::Surface { cursor, .. }) = self.source.as_ref() else {
            return false;
        };
        if cursor.surface != surface {
            return false;
        }
        self.clear()
    }

    pub fn apply_surface_offset(
        &mut self,
        surface: Resolved<WlSurfaceId>,
        dx: i32,
        dy: i32,
    ) -> bool {
        let Some(CursorSource::Surface { cursor, .. }) = self.source.as_mut() else {
            return false;
        };
        if cursor.surface != surface || (dx == 0 && dy == 0) {
            return false;
        }
        cursor.hotspot_x = clamp_i64_to_i32(i64::from(cursor.hotspot_x) - i64::from(dx));
        cursor.hotspot_y = clamp_i64_to_i32(i64::from(cursor.hotspot_y) - i64::from(dy));
        true
    }

    fn resolve_icon(
        &mut self,
        icon_names: &[&'static str],
    ) -> Option<(&'static str, NamedCursorAnimation)> {
        if self.is_builtin_theme() {
            return icon_names
                .iter()
                .find_map(|name| self.load_icon(name).map(|animation| (*name, animation)));
        }
        if let Some(found) = icon_names.iter().find_map(|name| {
            self.load_xcursor_icon(name)
                .map(|animation| (*name, animation))
        }) {
            return Some(found);
        }
        icon_names.iter().find_map(|name| {
            self.load_builtin_icon(name)
                .map(|animation| (*name, animation))
        })
    }

    /// The current named cursor at `size` pixels, using the same frame timing as the theme-size cursor.
    pub(crate) fn frame_at_size(
        &mut self,
        size: u32,
        now_msec: u32,
    ) -> Option<(CursorImage, Option<u32>)> {
        let (name, started_at_msec) = match self.source.as_ref()? {
            CursorSource::Named(cursor) => (cursor.name.clone(), cursor.started_at_msec),
            CursorSource::Surface { .. } => return None,
        };
        let animation = self.animation_at(&name, size.max(1))?;
        let (image, next_frame_in_msec) =
            select_animation_frame(&animation, started_at_msec, now_msec)?;
        Some((image.clone(), next_frame_in_msec))
    }

    fn animation_at(&mut self, icon_name: &str, size: u32) -> Option<NamedCursorAnimation> {
        if size == self.theme_size {
            return self.load_icon(icon_name);
        }
        if self.is_builtin_theme() {
            let key = (icon_name.to_string(), size);
            if let Some(cached) = self.sized_cache.get(&key) {
                return cached.clone();
            }
            let animation = self.load_builtin_animation(icon_name, size);
            self.sized_cache.insert(key, animation.clone());
            return animation;
        }
        self.load_xcursor_at_size(icon_name, size)
            .or_else(|| self.load_builtin_at_size(icon_name, size))
    }

    fn load_icon(&mut self, icon_name: &str) -> Option<NamedCursorAnimation> {
        if self.is_builtin_theme() {
            if let Some(animation) = self.cache.get(icon_name) {
                return animation.clone();
            }
            let animation = self.load_builtin_animation(icon_name, self.theme_size);
            self.cache.insert(icon_name.to_string(), animation.clone());
            return animation;
        }
        self.load_xcursor_icon(icon_name)
            .or_else(|| self.load_builtin_icon(icon_name))
    }

    fn load_xcursor_frames(&self, icon_name: &str) -> Option<Vec<parser::Image>> {
        if self.is_icon_blocked(icon_name) {
            return None;
        }
        self.theme
            .as_ref()?
            .load_icon(icon_name)
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| parser::parse_xcursor(&bytes))
    }

    fn load_xcursor_icon(&mut self, icon_name: &str) -> Option<NamedCursorAnimation> {
        if self.is_icon_blocked(icon_name) {
            return None;
        }
        if let Some(animation) = self.cache.get(icon_name) {
            return animation.clone();
        }
        let animation = self
            .load_xcursor_frames(icon_name)
            .and_then(|images| self.pick_best_animation(icon_name, images, self.theme_size));
        self.cache.insert(icon_name.to_string(), animation.clone());
        animation
    }

    fn load_xcursor_at_size(&mut self, icon_name: &str, size: u32) -> Option<NamedCursorAnimation> {
        if self.is_icon_blocked(icon_name) {
            return None;
        }
        let key = (icon_name.to_string(), size);
        if let Some(cached) = self.sized_cache.get(&key) {
            return cached.clone();
        }
        let animation = self
            .load_xcursor_frames(icon_name)
            .and_then(|images| self.pick_best_animation(icon_name, images, size));
        self.sized_cache.insert(key, animation.clone());
        animation
    }

    fn load_builtin_animation(&self, icon_name: &str, size: u32) -> Option<NamedCursorAnimation> {
        if self.is_icon_blocked(icon_name) {
            return None;
        }
        let frames = render_builtin_cursor(icon_name, size, self.palette)?;
        if frames.is_empty() {
            return None;
        }
        let total_duration_msec = frames
            .iter()
            .fold(0u32, |total, frame| total.saturating_add(frame.delay_msec.max(1)));
        Some(NamedCursorAnimation { frames, total_duration_msec })
    }

    fn load_builtin_icon(&mut self, icon_name: &str) -> Option<NamedCursorAnimation> {
        let animation = self.load_builtin_animation(icon_name, self.theme_size);
        if let Some(animation) = &animation {
            self.cache
                .insert(icon_name.to_string(), Some(animation.clone()));
        }
        animation
    }

    fn load_builtin_at_size(&mut self, icon_name: &str, size: u32) -> Option<NamedCursorAnimation> {
        let animation = self.load_builtin_animation(icon_name, size);
        if let Some(animation) = &animation {
            self.sized_cache
                .insert((icon_name.to_string(), size), Some(animation.clone()));
        }
        animation
    }

    fn pick_best_animation(
        &self,
        icon_name: &str,
        images: Vec<parser::Image>,
        size: u32,
    ) -> Option<NamedCursorAnimation> {
        let target = images.iter().min_by_key(|image| {
            (image.size.abs_diff(size), image.width.saturating_mul(image.height))
        })?;
        let (target_width, target_height) = (target.width, target.height);
        let mut frames = Vec::new();
        let mut total_duration_msec: u32 = 0;
        for image in images {
            if image.width != target_width || image.height != target_height {
                continue;
            }
            let frame = convert_cursor_image(icon_name, image)?;
            total_duration_msec = total_duration_msec.saturating_add(frame.delay_msec.max(1));
            frames.push(frame);
        }
        if frames.is_empty() {
            return None;
        }
        Some(NamedCursorAnimation { frames, total_duration_msec })
    }

    fn install_named_cursor(
        &mut self,
        owner: CursorOwner,
        resolved_name: &str,
        animation: NamedCursorAnimation,
    ) -> bool {
        let changed = !matches!(
            self.source.as_ref(),
            Some(CursorSource::Named(cursor))
                if cursor.owner == owner
                    && cursor.name == resolved_name
                    && cursor.animation == animation
        );
        if changed {
            self.source = Some(CursorSource::Named(NamedCursor {
                owner,
                name: resolved_name.to_string(),
                animation,
                started_at_msec: crate::utils::monotonic_time_msec(),
            }));
        }
        changed
    }

    pub fn owner_client_id(&self) -> Option<ClientId> {
        match self.source.as_ref()? {
            CursorSource::Named(cursor) => cursor.owner.client_id(),
            CursorSource::Surface { cursor } => Some(cursor.surface.client_id()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_block_icons(&mut self, names: &[&str]) {
        for name in names {
            self.blocked_icons.insert((*name).to_string());
            self.cache.insert((*name).to_string(), None);
        }
    }

    #[cfg(test)]
    pub(crate) fn test_cache_frames(&mut self, name: &str, frames: Vec<CursorImage>) {
        self.blocked_icons.remove(name);
        let total_duration_msec = frames
            .iter()
            .fold(0u32, |total, frame| total.saturating_add(frame.delay_msec.max(1)));
        self.cache
            .insert(name.to_string(), Some(NamedCursorAnimation { frames, total_duration_msec }));
    }

    #[cfg(test)]
    pub(crate) fn test_install_default_cursor(&mut self) -> bool {
        self.install_named_cursor(
            CursorOwner::Compositor,
            DEFAULT_ICON_NAMES[0],
            NamedCursorAnimation {
                frames: vec![CursorImage::new(
                    DEFAULT_ICON_NAMES[0].to_string(),
                    16,
                    16,
                    1,
                    1,
                    16,
                    vec![0xff; 16 * 16 * 4],
                )],
                total_duration_msec: 16,
            },
        )
    }
}

impl CursorOwner {
    fn client_id(self) -> Option<ClientId> {
        match self {
            CursorOwner::Client(client_id) => Some(client_id),
            CursorOwner::Compositor => None,
        }
    }
}

impl CursorImage {
    pub fn new(
        name: String,
        width: i32,
        height: i32,
        hotspot_x: i32,
        hotspot_y: i32,
        delay_msec: u32,
        pixels_rgba: Vec<u8>,
    ) -> Self {
        Self {
            name,
            width,
            height,
            hotspot_x,
            hotspot_y,
            delay_msec,
            content_fingerprint: fingerprint_cursor_content(width, height, &pixels_rgba),
            pixels_rgba,
        }
    }

    pub fn content_key(&self) -> CursorImageContentKey {
        CursorImageContentKey {
            width: self.width,
            height: self.height,
            fingerprint: self.content_fingerprint,
        }
    }
}

fn convert_cursor_image(icon_name: &str, image: parser::Image) -> Option<CursorImage> {
    let width = i32::try_from(image.width).ok()?;
    let height = i32::try_from(image.height).ok()?;
    let hotspot_x = i32::try_from(image.xhot).ok()?;
    let hotspot_y = i32::try_from(image.yhot).ok()?;
    Some(CursorImage::new(
        icon_name.to_string(),
        width,
        height,
        hotspot_x,
        hotspot_y,
        image.delay.max(1),
        image.pixels_rgba,
    ))
}

fn fingerprint_cursor_content(width: i32, height: i32, pixels_rgba: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    pixels_rgba.hash(&mut hasher);
    hasher.finish()
}

fn select_animation_frame(
    animation: &NamedCursorAnimation,
    started_at_msec: u32,
    now_msec: u32,
) -> Option<(&CursorImage, Option<u32>)> {
    let first = animation.frames.first()?;
    if animation.frames.len() == 1 {
        return Some((first, None));
    }
    let total_duration_msec = animation.total_duration_msec.max(1);
    let elapsed_in_cycle = now_msec.wrapping_sub(started_at_msec) % total_duration_msec;
    let mut elapsed_before_frame = 0u32;
    for frame in &animation.frames {
        let frame_duration = frame.delay_msec.max(1);
        let frame_end = elapsed_before_frame.saturating_add(frame_duration);
        if elapsed_in_cycle < frame_end {
            return Some((frame, Some(frame_end.saturating_sub(elapsed_in_cycle))));
        }
        elapsed_before_frame = frame_end;
    }
    Some((animation.frames.last()?, Some(1)))
}

fn clamp_i64_to_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use {
        super::{
            clamp_i64_to_i32, select_animation_frame, CursorImage, CursorSourceRef, CursorState,
            NamedCursorAnimation, DEFAULT_ICON_NAMES,
        },
        crate::{
            clients::ClientId,
            protocol_generated::WlSurfaceId,
            state::ObjectId,
            svg_cursor::{render_builtin_cursor, CursorPalette},
        },
        xcursor::parser,
    };

    #[test]
    fn surface_cursor_replaces_previous_source() {
        let mut cursor = CursorState::default();
        assert!(cursor.set_surface_cursor(
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(5),
                ObjectId::from(9usize),
            ),
            3,
            4,
        ));
        assert!(!cursor.set_surface_cursor(
            crate::clients::Resolved::new(
                ClientId::from_raw(1),
                WlSurfaceId::from(5),
                ObjectId::from(9usize),
            ),
            3,
            4,
        ));
        match cursor.source().unwrap() {
            CursorSourceRef::Surface { cursor } => {
                assert_eq!(cursor.surface.client_id(), ClientId::from_raw(1));
                assert_eq!(cursor.surface.wayland_id(), WlSurfaceId::from(5));
                assert_eq!(cursor.surface.object_id(), ObjectId::from(9usize));
            }
            other => panic!("unexpected cursor source: {other:?}"),
        }
    }

    #[test]
    fn clear_surface_only_clears_matching_surface() {
        let mut cursor = CursorState::default();
        cursor.set_surface_cursor(
            crate::clients::Resolved::new(
                ClientId::from_raw(2),
                WlSurfaceId::from(7),
                ObjectId::from(11usize),
            ),
            0,
            0,
        );
        assert!(!cursor.clear_surface(crate::clients::Resolved::new(
            ClientId::from_raw(2),
            WlSurfaceId::from(99),
            ObjectId::from(12usize),
        )));
        assert!(cursor.clear_surface(crate::clients::Resolved::new(
            ClientId::from_raw(2),
            WlSurfaceId::from(7),
            ObjectId::from(11usize),
        )));
        assert!(cursor.source().is_none());
    }

    #[test]
    fn applying_surface_offset_updates_cursor_hotspot() {
        let mut cursor = CursorState::default();
        cursor.set_surface_cursor(
            crate::clients::Resolved::new(
                ClientId::from_raw(3),
                WlSurfaceId::from(9),
                ObjectId::from(14usize),
            ),
            12,
            15,
        );

        assert!(cursor.apply_surface_offset(
            crate::clients::Resolved::new(
                ClientId::from_raw(3),
                WlSurfaceId::from(9),
                ObjectId::from(14usize),
            ),
            3,
            -2,
        ));
        match cursor.source().unwrap() {
            CursorSourceRef::Surface { cursor, .. } => {
                assert_eq!(cursor.hotspot_x, 9);
                assert_eq!(cursor.hotspot_y, 17);
            }
            other => panic!("unexpected cursor source: {other:?}"),
        }
    }

    #[test]
    fn applying_surface_offset_clamps_hotspot_to_i32_range() {
        assert_eq!(clamp_i64_to_i32(i64::from(i32::MAX) + 20), i32::MAX);
        assert_eq!(clamp_i64_to_i32(i64::from(i32::MIN) - 20), i32::MIN);
    }

    #[test]
    fn pick_best_animation_keeps_all_frames_for_best_size_bucket() {
        let cursor = CursorState::default();
        let animation = cursor
            .pick_best_animation(
                "wait",
                vec![
                    parser::Image {
                        size: 24,
                        width: 24,
                        height: 24,
                        xhot: 1,
                        yhot: 2,
                        delay: 40,
                        pixels_rgba: vec![0; 24 * 24 * 4],
                        pixels_argb: vec![0; 24 * 24 * 4],
                    },
                    parser::Image {
                        size: 24,
                        width: 24,
                        height: 24,
                        xhot: 3,
                        yhot: 4,
                        delay: 60,
                        pixels_rgba: vec![1; 24 * 24 * 4],
                        pixels_argb: vec![1; 24 * 24 * 4],
                    },
                    parser::Image {
                        size: 48,
                        width: 48,
                        height: 48,
                        xhot: 5,
                        yhot: 6,
                        delay: 80,
                        pixels_rgba: vec![2; 48 * 48 * 4],
                        pixels_argb: vec![2; 48 * 48 * 4],
                    },
                ],
                24,
            )
            .unwrap();

        assert_eq!(animation.frames.len(), 2);
        assert_eq!(animation.frames[0].hotspot_x, 1);
        assert_eq!(animation.frames[1].hotspot_x, 3);
        assert_eq!(animation.total_duration_msec, 100);
    }

    #[test]
    fn select_animation_frame_respects_frame_delays() {
        let animation = NamedCursorAnimation {
            frames: vec![
                CursorImage::new("wait".to_string(), 24, 24, 1, 2, 40, vec![0; 4]),
                CursorImage::new("wait".to_string(), 24, 24, 3, 4, 60, vec![1; 4]),
            ],
            total_duration_msec: 100,
        };

        let (image0, next0) = select_animation_frame(&animation, 10, 10).unwrap();
        assert_eq!(image0.hotspot_x, 1);
        assert_eq!(next0, Some(40));

        let (image1, next1) = select_animation_frame(&animation, 10, 55).unwrap();
        assert_eq!(image1.hotspot_x, 3);
        assert_eq!(next1, Some(55));

        let (image_loop, _) = select_animation_frame(&animation, 10, 120).unwrap();
        assert_eq!(image_loop.hotspot_x, 1);
    }

    #[test]
    fn cursor_content_key_ignores_hotspot_and_delay() {
        let image_a = CursorImage::new("wait".to_string(), 24, 24, 1, 2, 40, vec![7; 24 * 24 * 4]);
        let image_b = CursorImage::new("wait".to_string(), 24, 24, 9, 8, 90, vec![7; 24 * 24 * 4]);

        assert_eq!(image_a.content_key(), image_b.content_key());
    }

    #[test]
    fn test_default_cursor_is_compositor_owned() {
        let mut cursor = CursorState::default();

        assert!(cursor.test_install_default_cursor());
        assert!(matches!(
            cursor.source().unwrap(),
            CursorSourceRef::Named { owner_client_id: None, name, .. }
                if name == DEFAULT_ICON_NAMES[0]
        ));
    }

    #[test]
    fn compositor_default_replaces_client_owned_cursor() {
        let mut cursor = CursorState::default();
        assert!(cursor.set_surface_cursor(
            crate::clients::Resolved::new(
                ClientId::from_raw(4),
                WlSurfaceId::from(12),
                ObjectId::from(18usize),
            ),
            2,
            3,
        ));

        assert!(cursor.test_install_default_cursor());
        assert!(matches!(
            cursor.source().unwrap(),
            CursorSourceRef::Named { owner_client_id: None, .. }
        ));
    }

    #[test]
    fn clear_for_client_does_not_clear_compositor_default() {
        let mut cursor = CursorState::default();
        cursor.test_install_default_cursor();

        assert!(!cursor.clear_for_client(ClientId::from_raw(9)));
        assert!(matches!(
            cursor.source().unwrap(),
            CursorSourceRef::Named { owner_client_id: None, .. }
        ));
    }

    #[test]
    fn default_image_is_the_first_cached_frame() {
        let mut cursor = CursorState::new("tema-missing-cursor-theme".to_string(), 24);
        cursor.test_block_icons(DEFAULT_ICON_NAMES);
        assert!(cursor.default_image().is_none());
        let first = CursorImage::new("default".to_string(), 1, 1, 2, 3, 1, vec![1, 2, 3, 4]);
        let second = CursorImage::new("default".to_string(), 1, 1, 0, 0, 1, vec![5, 6, 7, 8]);
        cursor.test_cache_frames("default", vec![first.clone(), second]);
        assert_eq!(
            cursor
                .default_image()
                .as_ref()
                .map(|image| &image.pixels_rgba),
            Some(&first.pixels_rgba)
        );
    }

    #[test]
    fn image_at_uses_a_cached_frame_of_the_asked_size() {
        let mut cursor = CursorState::new("tema-missing-cursor-theme".to_string(), 24);
        cursor.test_block_icons(DEFAULT_ICON_NAMES);
        let large = CursorImage::new("default".to_string(), 48, 48, 4, 5, 1, vec![9; 48 * 48 * 4]);
        cursor.test_cache_frames("default", vec![large.clone()]);
        assert_eq!(cursor.image_at(48).as_ref().map(|image| image.width), Some(48));
        assert_eq!(cursor.theme_size, 24);
        assert_eq!(
            cursor.image_at(48).as_ref().map(|image| &image.pixels_rgba),
            Some(&large.pixels_rgba)
        );
    }

    #[test]
    fn builtin_tema_theme_renders_and_recolors_on_palette_change() {
        let mut cursor = CursorState::new("tema".into(), 24);
        assert!(cursor.set_default_named_cursor());
        let default_img = cursor.default_image().unwrap();
        assert_eq!(default_img.width, 24);
        assert_eq!(default_img.height, 24);

        assert!(cursor.set_compositor_named_cursor(&["wait"]));
        let wait_anim = cursor.load_icon("wait").unwrap();
        assert_eq!(wait_anim.frames.len(), 12);
        let started_at_msec = match cursor.source.as_ref().unwrap() {
            super::CursorSource::Named(named) => named.started_at_msec,
            other => panic!("unexpected cursor source: {other:?}"),
        };
        let (wait_36, next_frame) = cursor.frame_at_size(36, started_at_msec).unwrap();
        assert_eq!(wait_36.width, 36);
        assert_eq!(wait_36.height, 36);
        assert_eq!(next_frame, Some(60));

        let before_key = match cursor.source_at(started_at_msec).unwrap() {
            CursorSourceRef::Named { name, image, .. } => {
                assert_eq!(name, "wait");
                image.content_key()
            }
            other => panic!("unexpected cursor source: {other:?}"),
        };

        assert!(!cursor.set_theme_with_palette("tema".into(), 24, CursorPalette::ClearNavy));
        assert!(cursor.set_theme_with_palette("tema".into(), 24, CursorPalette::TokyoNight));

        let restored_started_at = match cursor.source.as_ref().unwrap() {
            super::CursorSource::Named(named) => named.started_at_msec,
            other => panic!("unexpected cursor source: {other:?}"),
        };
        let after_key = match cursor.source_at(restored_started_at).unwrap() {
            CursorSourceRef::Named { name, image, .. } => {
                assert_eq!(name, "wait");
                image.content_key()
            }
            other => panic!("unexpected cursor source: {other:?}"),
        };
        assert_ne!(before_key, after_key);

        let (wait_36_after, _) = cursor.frame_at_size(36, restored_started_at).unwrap();
        assert_ne!(wait_36.content_key(), wait_36_after.content_key());
    }

    #[test]
    fn missing_xcursor_theme_falls_back_to_builtin_svg() {
        let mut cursor = CursorState::new("custom-xcursor-theme".into(), 24);
        cursor.theme = None;
        assert!(cursor.set_default_named_cursor());
        let expected = render_builtin_cursor("default", 24, CursorPalette::ClearNavy)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        match cursor.source_at(0).unwrap() {
            CursorSourceRef::Named { name, image, .. } => {
                assert_eq!(name, "default");
                assert_eq!(image.width, 24);
                assert_eq!(image.height, 24);
                assert_eq!(image.content_key(), expected.content_key());
                assert_eq!(image.pixels_rgba, expected.pixels_rgba);
            }
            other => panic!("unexpected cursor source: {other:?}"),
        }
    }
}
