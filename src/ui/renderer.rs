//! A GL software stack can allocate a compiler and a thread pool for a simple
//! file list. Keep GTK's normal selection unless software rendering is certain.
use gtk::{gio, glib, prelude::*};
use std::{env, fs, io, path::Path};

fn two_dimensional_gpu(device: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(device)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(b"virtio") {
            continue;
        }
        let path = entry.path();
        if fs::read_to_string(path.join("device"))?.trim() != "0x0010" {
            continue;
        }
        let features = fs::read_to_string(path.join("features"))?;
        let bits = features.trim().as_bytes();
        // Linux virtio sysfs prints features in increasing bit order. Require
        // no VIRGL (0), RESOURCE_BLOB (3) or CONTEXT_INIT (4).
        return Ok(bits.len() >= 32
            && bits.iter().all(|b| matches!(b, b'0' | b'1'))
            && [0, 3, 4].into_iter().all(|n| bits[n] == b'0'));
    }
    Ok(false)
}

fn only_software_drm(drm: &Path) -> io::Result<bool> {
    let mut found = false;
    for entry in fs::read_dir(drm)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b"renderD") {
            if !two_dimensional_gpu(&entry.path().join("device"))? {
                return Ok(false);
            }
            found = true;
        }
    }
    Ok(found)
}

pub(super) struct Renderer {
    local_override: bool,
}

impl Renderer {
    /// Called once, on the initial thread before GTK or any worker starts.
    pub fn prepare() -> Self {
        let prefer_cairo = env::var_os("GSK_RENDERER").is_none()
            && env::var_os("DRI_PRIME").is_none()
            && env::var_os("MESA_LOADER_DRIVER_OVERRIDE").is_none()
            && env::var_os("GALLIUM_DRIVER").is_none()
            && env::var_os("VK_DRIVER_FILES").is_none()
            && env::var_os("VK_ICD_FILENAMES").is_none()
            && (matches!(
                env::var("LIBGL_ALWAYS_SOFTWARE").as_deref(),
                Ok("1" | "true")
            ) || only_software_drm(Path::new("/sys/class/drm")).unwrap_or(false));
        Self {
            local_override: prefer_cairo && glib::setenv("GSK_RENDERER", "cairo", false).is_ok(),
        }
    }

    /// Opening a document must not change the renderer of its default app.
    pub fn launch_context(&self) -> Option<gio::AppLaunchContext> {
        self.local_override.then(|| {
            let context = gio::AppLaunchContext::new();
            context.unsetenv("GSK_RENDERER");
            context
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_mixed_and_accelerated_devices_keep_gtk_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!only_software_drm(root).unwrap());
        let gpu = root.join("renderD128/device/virtio0");
        fs::create_dir_all(&gpu).unwrap();
        fs::write(gpu.join("device"), "0x0010\n").unwrap();
        assert!(only_software_drm(root).is_err());
        for flags in ["0", "zzzzz", "10000", "00010", "00001"] {
            let data = if flags.len() == 5 {
                format!("{flags}{}\n", "0".repeat(59))
            } else {
                flags.into()
            };
            fs::write(gpu.join("features"), data).unwrap();
            assert!(!only_software_drm(root).unwrap());
        }
        fs::write(gpu.join("features"), format!("01{}\n", "0".repeat(126))).unwrap();
        assert!(only_software_drm(root).unwrap());
        fs::create_dir_all(root.join("renderD129/device")).unwrap();
        assert!(!only_software_drm(root).unwrap());
    }

    #[test]
    fn a_renderer_chosen_by_the_user_is_not_removed_from_launches() {
        let user = Renderer {
            local_override: false,
        };
        assert!(user.launch_context().is_none());
        let local = Renderer {
            local_override: true,
        };
        assert!(
            local
                .launch_context()
                .unwrap()
                .environment()
                .iter()
                .all(|kv| !kv.as_encoded_bytes().starts_with(b"GSK_RENDERER="))
        );
    }
}
