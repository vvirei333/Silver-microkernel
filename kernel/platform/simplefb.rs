//! Minimal boot framebuffer: the "simplefb" contract (a base, stride, size
//! and pixel format provided by the bootloader). This is presentation only;
//! no GPU, DRM, surfaces or input.
//!
//! The canvas is pure and host-tested. The kernel boot path maps the physical
//! base and paints one panel: on the Redmi `cont_splash` is 0x5C00_0000,
//! 720x1650, stride 720, 32-bit ARGB; on QEMU a small synthetic surface
//! validates the writer without a display.

/// Pixel format of a simple framebuffer. `Argb8888` stores `0xAARRGGBB` in a
/// little-endian u32, the same layout the Redmi splash region uses.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PixelFormat {
    Argb8888,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Info {
    pub base: u64,
    pub width: usize,
    pub height: usize,
    /// Pixels per row; may be larger than `width` for alignment.
    pub stride: usize,
    pub format: PixelFormat,
}

impl Info {
    pub fn row_bytes(self) -> Option<usize> {
        self.stride.checked_mul(4)
    }

    pub fn bytes(self) -> Option<usize> {
        self.stride.checked_mul(self.height)?.checked_mul(4)
    }
}

/// The Redmi 10C `cont_splash_region` proved during the previous bring-up.
pub const FOG_PANEL: Info = Info {
    base: 0x5C00_0000,
    width: 720,
    height: 1650,
    stride: 720,
    format: PixelFormat::Argb8888,
};

/// Resolves the boot framebuffer from the live device tree.
///
/// Two descriptions are accepted, both vendor-neutral:
///
/// * a `simple-framebuffer` node with `reg` + `width` + `height` (+ optional
///   `stride`), the portable binding;
/// * an MDP/DSI `cont_splash` reservation for the base and the panel node's
///   `qcom,mdss-dsi-panel-width`/`-height` for the geometry. That is how the
///   Qualcomm bootloader describes a phone panel: the scanout memory lives in
///   `/reserved-memory`, the pixel geometry in the panel node.
///
/// Returns `None` when the tree does not describe a usable framebuffer; the
/// caller then decides whether a board-specific fallback is warranted.
pub fn from_fdt(data: &[u8]) -> Option<Info> {
    let tree = crate::fdt::Fdt::new(data)?;
    // A phone tree carries every panel variant the kernel supports. The
    // bootloader names the one it actually lit in `/chosen/bootargs`
    // (`msm_drm.dsi_display0=...`, `androidboot.lcmtype=...`); pick that node
    // instead of the first panel in tree order.
    let selection = active_panel_name(tree.chosen_bootargs());
    let lcm = active_lcm_name(tree.chosen_bootargs());
    let mut found = FramebufferFinder {
        selection,
        lcm,
        ..FramebufferFinder::default()
    };
    tree.walk_events(&mut |event| match event {
        crate::fdt::NodeEvent::Begin { name, .. } => found.begin(name),
        crate::fdt::NodeEvent::Property { name, value, .. } => found.property(name, value),
        crate::fdt::NodeEvent::End { .. } => found.end(),
    })?;

    let splash = tree.reserved_region_starting(&["cont_splash", "cont-splash", "splash"]);
    let base = found.simple_base.or_else(|| splash.map(|region| region.start))?;
    let (width, height, stride) = if found.simple_base.is_some() {
        (found.simple_width, found.simple_height, found.simple_stride)
    } else {
        (found.panel_width, found.panel_height, 0)
    };
    if base == 0 || width == 0 || height == 0 {
        return None;
    }
    let stride = if stride == 0 { width } else { stride };
    if stride < width {
        return None;
    }
    let info = Info {
        base,
        width: width as usize,
        height: height as usize,
        stride: stride as usize,
        format: PixelFormat::Argb8888,
    };
    // Reject a description whose rows could never fit the address space, or
    // one whose geometry does not fit inside the splash reservation.
    let bytes = info.bytes()?;
    if width > 4096 || height > 8192 {
        return None;
    }
    if found.simple_base.is_none() {
        if let Some(region) = splash {
            if bytes as u64 > region.end.saturating_sub(region.start) {
                return None;
            }
        }
    }
    Some(info)
}

#[derive(Clone, Copy, Default)]
struct NodeAggregate {
    simplefb: bool,
    panel: bool,
    selected: bool,
    base: u64,
    width: u32,
    height: u32,
    stride: u32,
}

/// The panel the bootloader says it lit, from `/chosen/bootargs`.
fn active_panel_name(bootargs: Option<&str>) -> Option<&str> {
    for token in bootargs?.split_whitespace() {
        if let Some(value) = token.strip_prefix("msm_drm.dsi_display0=") {
            let value = value.split(':').next().unwrap_or(value);
            let value = value.strip_prefix("qcom,").unwrap_or(value);
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

fn active_lcm_name(bootargs: Option<&str>) -> Option<&str> {
    for token in bootargs?.split_whitespace() {
        if let Some(value) = token.strip_prefix("androidboot.lcmtype=") {
            let value = value.split(':').next().unwrap_or(value);
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Compares names ignoring case, `qcom,`, dashes/underscores and a trailing
/// `_display` (the lcmtype suffix). Vendor trees spell the same panel with
/// dashes in `compatible` and underscores in the bootloader command line.
fn name_matches(text: &str, wanted: &str) -> bool {
    let text = text.strip_prefix("qcom,").unwrap_or(text);
    let wanted = wanted.strip_prefix("qcom,").unwrap_or(wanted);
    let wanted_base = wanted.strip_suffix("_display").unwrap_or(wanted);
    normalized_eq(text, wanted) || normalized_eq(text, wanted_base)
}

fn normalized_eq(a: &str, b: &str) -> bool {
    let mut left = a
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .map(|byte| byte.to_ascii_lowercase());
    let mut right = b
        .bytes()
        .filter(|byte| byte.is_ascii_alphanumeric())
        .map(|byte| byte.to_ascii_lowercase());
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}

/// Collects the first usable framebuffer/panel description in one walk.
struct FramebufferFinder<'a> {
    /// `msm_drm.dsi_display0` compatible tail, when the bootloader published it.
    selection: Option<&'a str>,
    /// `androidboot.lcmtype` node label, when published.
    lcm: Option<&'a str>,
    depth: usize,
    nodes: [NodeAggregate; 24],
    simple_base: Option<u64>,
    simple_width: u32,
    simple_height: u32,
    simple_stride: u32,
    panel_width: u32,
    panel_height: u32,
}

impl Default for FramebufferFinder<'_> {
    fn default() -> Self {
        Self {
            selection: None,
            lcm: None,
            depth: 0,
            nodes: [NodeAggregate::default(); 24],
            simple_base: None,
            simple_width: 0,
            simple_height: 0,
            simple_stride: 0,
            panel_width: 0,
            panel_height: 0,
        }
    }
}

impl FramebufferFinder<'_> {
    fn begin(&mut self, name: &str) {
        if self.depth < self.nodes.len() {
            let selected = self.selection.map_or(false, |wanted| name_matches(name, wanted))
                || self.lcm.map_or(false, |wanted| name_matches(name, wanted));
            self.nodes[self.depth] = NodeAggregate {
                selected,
                ..NodeAggregate::default()
            };
        }
        self.depth = (self.depth + 1).min(self.nodes.len());
    }

    fn property(&mut self, name: &str, value: &[u8]) {
        let Some(node) = self.depth.checked_sub(1).and_then(|i| self.nodes.get_mut(i)) else {
            return;
        };
        match name {
            "compatible" => {
                let mut rest = value;
                while let Some(text) = next_dt_string(&mut rest) {
                    if text.contains("simple-framebuffer") {
                        node.simplefb = true;
                    }
                    if self.selection.map_or(false, |name| name_matches(text, name))
                        || self.lcm.map_or(false, |name| name_matches(text, name))
                    {
                        node.selected = true;
                    }
                }
            }
            "label" => {
                if let Some(text) = first_dt_string(value) {
                    if self.selection.map_or(false, |name| name_matches(text, name))
                        || self.lcm.map_or(false, |name| name_matches(text, name))
                    {
                        node.selected = true;
                    }
                }
            }
            "reg" if node.base == 0 => {
                if let Some(base) = first_reg_address(value) {
                    node.base = base;
                }
            }
            "width" => node.width = read_be32(value, 0).unwrap_or(0),
            "height" => node.height = read_be32(value, 0).unwrap_or(0),
            "stride" => node.stride = read_be32(value, 0).unwrap_or(0),
            "qcom,mdss-dsi-panel-width" => {
                node.panel = true;
                node.width = read_be32(value, 0).unwrap_or(0);
            }
            "qcom,mdss-dsi-panel-height" => {
                node.panel = true;
                node.height = read_be32(value, 0).unwrap_or(0);
            }
            _ => {}
        }
    }

    fn end(&mut self) {
        let Some(index) = self.depth.checked_sub(1) else {
            return;
        };
        self.depth = index;
        let node = self.nodes[index];
        if node.simplefb && node.base != 0 && self.simple_base.is_none() && node.width != 0 {
            self.simple_base = Some(node.base);
            self.simple_width = node.width;
            self.simple_height = node.height;
            self.simple_stride = node.stride;
        }
        if node.panel && node.width != 0 && node.height != 0 {
            let has_selection = self.selection.is_some() || self.lcm.is_some();
            if node.selected || (!has_selection && self.panel_width == 0) {
                self.panel_width = node.width;
                self.panel_height = node.height;
            }
        }
    }
}

fn first_dt_string(value: &[u8]) -> Option<&str> {
    let end = value.iter().position(|&byte| byte == 0)?;
    core::str::from_utf8(&value[..end]).ok()
}

fn next_dt_string<'a>(rest: &mut &'a [u8]) -> Option<&'a str> {
    if rest.is_empty() {
        return None;
    }
    let end = rest.iter().position(|&byte| byte == 0)?;
    let text = core::str::from_utf8(&rest[..end]).ok()?;
    *rest = &rest[end + 1..];
    Some(text)
}

fn read_be32(value: &[u8], offset: usize) -> Option<u32> {
    let bytes = value.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// First `reg` address, accepting the 2/2 and 1/1 cell layouts.
fn first_reg_address(value: &[u8]) -> Option<u64> {
    if value.len() >= 16 {
        let bytes: [u8; 8] = value[0..8].try_into().ok()?;
        let address = u64::from_be_bytes(bytes);
        if address != 0 {
            return Some(address);
        }
    }
    if value.len() >= 8 {
        let address = u32::from_be_bytes([value[0], value[1], value[2], value[3]]) as u64;
        if address != 0 {
            return Some(address);
        }
    }
    None
}

/// A window into a packed 32-bit framebuffer. Writes outside `width`/`height`
/// are ignored; the stride padding is never touched.
pub struct Canvas<'a> {
    pixels: &'a mut [u32],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

impl<'a> Canvas<'a> {
    pub fn new(
        pixels: &'a mut [u32],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Option<Self> {
        if width == 0 || height == 0 || stride < width {
            return None;
        }
        if stride.checked_mul(height)? > pixels.len() {
            return None;
        }
        Some(Self {
            pixels,
            width,
            height,
            stride,
        })
    }

    pub fn fill(&mut self, color: u32) {
        for row in 0..self.height {
            let start = row * self.stride;
            self.pixels[start..start + self.width].fill(color);
        }
    }

    /// Fills `[x, x+w) x [y, y+h)` clipped to the canvas.
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        if x >= self.width || y >= self.height || w == 0 || h == 0 {
            return;
        }
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for row in y..y1 {
            let start = row * self.stride + x;
            self.pixels[start..start + (x1 - x)].fill(color);
        }
    }

    pub fn put(&mut self, x: usize, y: usize, color: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        self.pixels[y * self.stride + x] = color;
        true
    }

    /// A vertical RGB gradient with a horizontal accent band and a moon-like
    /// disc. Enough to prove the panel path on a UART-less device.
    pub fn paint_boot(&mut self) {
        let top = (10u32, 16u32, 30u32);
        let bottom = (3u32, 5u32, 10u32);
        for row in 0..self.height {
            let t = if self.height > 1 { (row * 255 / (self.height - 1)) as i64 } else { 0 };
            let red = top.0 as i64 + (bottom.0 as i64 - top.0 as i64) * t / 255;
            let green = top.1 as i64 + (bottom.1 as i64 - top.1 as i64) * t / 255;
            let blue = top.2 as i64 + (bottom.2 as i64 - top.2 as i64) * t / 255;
            let color = 0xFF00_0000
                | ((red as u32) << 16)
                | ((green as u32) << 8)
                | blue as u32;
            self.fill_rect(0, row, self.width, 1, color);
        }
        // Accent band and a centred card: unmistakable on a photo.
        let band = self.height / 3;
        self.fill_rect(self.width / 10, band, self.width * 8 / 10, 8, 0xFF39_D2FF);
        let card_w = self.width * 3 / 5;
        let card_h = self.height / 6;
        self.fill_rect(
            (self.width - card_w) / 2,
            band + self.height / 8,
            card_w,
            card_h,
            0xFF11_1826,
        );
        // A pale disc in the upper-right, the same motif as the wallpaper.
        let radius = self.width / 8;
        let cx = self.width * 3 / 4;
        let cy = self.height / 4;
        let r2 = radius * radius;
        let left = cx.saturating_sub(radius);
        let top = cy.saturating_sub(radius);
        for dy in 0..=radius * 2 {
            for dx in 0..=radius * 2 {
                let x = left + dx;
                let y = top + dy;
                let ox = dx as isize - radius as isize;
                let oy = dy as isize - radius as isize;
                if (ox * ox + oy * oy) as usize <= r2 {
                    let _ = self.put(x, y, 0xFFE8_ECF8);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Canvas, FOG_PANEL};

    #[test]
    fn canvas_validates_stride_and_bounds() {
        let mut pixels = [0xFFFF_FFFFu32; 5 * 3];
        assert!(Canvas::new(&mut pixels, 4, 3, 2).is_none());
        assert!(Canvas::new(&mut pixels, 4, 3, 6).is_none());
        let mut canvas = Canvas::new(&mut pixels, 4, 3, 5).unwrap();
        canvas.fill(0xFF00_00FF);
        assert_eq!(canvas.put(0, 0, 0xFF12_3456), true);
        assert_eq!(canvas.put(4, 0, 0xFF12_3456), false);
        assert_eq!(canvas.put(0, 3, 0xFF12_3456), false);
        assert_eq!(canvas.pixels[0], 0xFF12_3456);
        // The stride padding belongs to nobody.
        assert_eq!(canvas.pixels[4], 0xFFFF_FFFF);
        assert_eq!(canvas.pixels[5 * 2 + 4], 0xFFFF_FFFF);
    }

    #[test]
    fn boot_panel_paints_gradient_band_and_disc() {
        let mut pixels = [0u32; 64 * 48];
        let mut canvas = Canvas::new(&mut pixels, 64, 48, 64).unwrap();
        canvas.paint_boot();
        // Top and bottom rows differ; the accent band is exact; the disc is
        // pale in the upper-right.
        assert_ne!(pixels[0], pixels[64 * 47]);
        assert_eq!(pixels[64 * (48 / 3) + 32], 0xFF39_D2FF);
        assert_eq!(pixels[64 * 12 + 48], 0xFFE8_ECF8);
        assert_eq!(FOG_PANEL.width, 720);
        assert_eq!(FOG_PANEL.bytes(), Some(720 * 1650 * 4));
    }
}
