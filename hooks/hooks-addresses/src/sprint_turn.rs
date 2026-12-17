//! Fixed-base Blacklist executables verified against the movement update.
//! Identify the file first, then validate the loaded instructions in case
//! another mod already changed one of the calls.

use sha2::Digest;
use sha2::Sha256;

use crate::crash_fixes::Image;

pub const PREPARE_SLOT: usize = 0x28c;
// From the virtual call past the two spring calls and their return stores.
pub const GROUP_LEN: usize = 0x2e;

pub struct Layout {
    pub renderer: &'static str,
    file_hashes: &'static [&'static str],
    image_end: usize,
    pub movement: usize,
    update: usize,
    prepare: usize,
    pub group: usize,
    pub velocity: usize,
    pub average: usize,
    pub first: usize,
    pub second: usize,
    spring: usize,
    tick: usize,
    pub class_names: usize,
    pub windows_viewport: u32,
    code_sha256: &'static str,
}

pub static DX9: Layout = Layout {
    renderer: "DX9",
    file_hashes: &[
        "158efc5d0940fcaf3e4b16952c8f8861e16061509d9eb8eb5ff4ae3249bb5a05", // Steam
        "7fcd3a18d4dcc692719984b07268bd42764108e7df37049f1490f20929f9925d", // Ubisoft Connect
    ],
    image_end: 0x034d_d000,
    movement: 0x02ba_8d24,
    update: 0x0183_def0,
    prepare: 0x017d_cc50,
    group: 0x0183_ec06,
    velocity: 0x017d_d5ae,
    average: 0x00fc_91b0,
    first: 0x0176_aa20,
    second: 0x0176_aab0,
    spring: 0x007a_c830,
    tick: 0x0104_93a9,
    class_names: 0x032d_21c0,
    windows_viewport: 0x02bf_cd24,
    code_sha256: "93b98e0a9162985e14ee0dd3de369eb6946283934c5ae5a0a8feea05212f90f6",
};

pub static DX11: Layout = Layout {
    renderer: "DX11",
    file_hashes: &[
        "c6b9f330fac1412f19f32a6fd86edb4c66291a6902611e9433b9b0ea659eb4bc", // Steam
        "c52b3d0927591e477424f389ff0b1314a300938e19ce61a7b0a7bc09f81c2c89", // Ubisoft Connect
    ],
    image_end: 0x0355_9000,
    movement: 0x02bc_3c74,
    update: 0x015a_c4b0,
    prepare: 0x0154_9e30,
    group: 0x015a_d1c6,
    velocity: 0x0154_a78e,
    average: 0x00d3_35b0,
    first: 0x014d_8e80,
    second: 0x014d_8f10,
    spring: 0x0050_08b0,
    tick: 0x00db_3949,
    class_names: 0x033a_0218,
    windows_viewport: 0x02c4_ea4c,
    code_sha256: "84c94951bea7aad167c748d58f64e54b35396a9efd93d9d9e370de8f07731e66",
};

pub fn for_hash(hash: [u8; 32]) -> Option<&'static Layout> {
    let hash = crate::hex(hash);
    [&DX9, &DX11].into_iter().find(|l| l.file_hashes.contains(&hash.as_str()))
}

impl Layout {
    pub fn matches(&self, image: &Image<'_>) -> bool {
        if image.image != (0x0040_0000..self.image_end)
            || image.u32(self.movement + PREPARE_SLOT) != Some(self.prepare)
            || image.u32(self.movement + 0x98) != Some(self.update)
            || image.rel32_target(self.velocity + 1) != Some(self.average)
            || image.rel32_target(self.group + 0x11) != Some(self.first)
            || image.rel32_target(self.group + 0x27) != Some(self.second)
        {
            return false;
        }
        // The two call sites including setup and stores, both spring callers,
        // the shared spring, the 36-vector average and the actor update.
        let mut digest = Sha256::new();
        for (start, len) in [
            (self.group - 0x1f, 0x63),
            (self.velocity - 0x2b, 0x3a),
            (self.first, 0x1af),
            (self.spring, 0x2c8),
            (self.average, 0x3c7),
            (self.tick, 0x1c),
        ] {
            let Some(bytes) = image.bytes(start, len) else {
                return false;
            };
            digest.update(bytes);
        }
        crate::hex(digest.finalize()) == self.code_sha256
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_files_and_missing_sections_are_not_supported() {
        assert!(for_hash([0; 32]).is_none());
        for layout in [&DX9, &DX11] {
            assert!(!layout.matches(&Image {
                image: 0x0040_0000..layout.image_end,
                text: &[],
                text_va: 0,
                rdata: &[],
                rdata_va: 0,
            }));
        }
    }

    fn verify(var: &str, layout: &Layout, other: &Layout) {
        let bytes = std::fs::read(std::env::var_os(var).unwrap()).unwrap();
        let selected = for_hash(Sha256::digest(&bytes).into()).expect("unsupported executable");
        assert!(std::ptr::eq(selected, layout));
        let mut image = Image::from_pe(&bytes).unwrap();
        assert!(layout.matches(&image));
        assert!(!other.matches(&image));
        assert!(image.rdata_range().contains(&(layout.windows_viewport as usize)));
        assert!(image.image.contains(&(layout.class_names + 7)));
        let mut text = image.text.to_vec();
        for site in [
            layout.group,
            layout.velocity,
            layout.first,
            layout.second,
            layout.group + GROUP_LEN,
            layout.spring + 0x99,
            layout.average,
            layout.tick,
        ] {
            let offset = site - image.text_va;
            text[offset] ^= 1;
            assert!(!layout.matches(&Image {
                text: &text,
                image: image.image.clone(),
                ..image
            }));
            text[offset] ^= 1;
        }
        let mut rdata = image.rdata.to_vec();
        rdata[layout.movement + PREPARE_SLOT - image.rdata_va] ^= 1;
        assert!(!layout.matches(&Image {
            rdata: &rdata,
            image: image.image.clone(),
            ..image
        }));
        image.image.start += 0x1000;
        assert!(!layout.matches(&image));
    }

    #[test]
    #[ignore = "set BLACKLIST_DX9_EXE to the local DX9 executable"]
    fn verify_local_dx9_and_reject_conflicting_edits() {
        verify("BLACKLIST_DX9_EXE", &DX9, &DX11);
    }

    #[test]
    #[ignore = "set BLACKLIST_DX11_EXE to the local DX11 executable"]
    fn verify_local_dx11_and_reject_conflicting_edits() {
        verify("BLACKLIST_DX11_EXE", &DX11, &DX9);
    }
}
