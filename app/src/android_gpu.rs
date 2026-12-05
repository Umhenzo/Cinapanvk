//! Android-only alternate Vulkan driver loading for the bundled Mesa PanVK package.
//!
//! The AdrenoTools hook keeps Android's Vulkan loader ABI intact while redirecting
//! the vendor-driver load into the app-private PanVK directory. The loader handles
//! are retained until wgpu-hal destroys the Vulkan instance.

use std::{
    ffi::{CString, c_void},
    fs,
    path::PathBuf,
    sync::OnceLock,
};

use anyhow::{Context, Result, bail, ensure};
use ash::{Entry, vk};
use ash::vk::Handle as _;
use bevy::render::settings::WgpuSettings;

const DRIVER_VERSION: &str = "26.3.1-795ca7ff";
const DRIVER_LIBRARY: &str = "libvulkan_panfrost.so";
const ADRENOTOOLS_LIBRARY: &str = "libadrenotools.so";
const ADRENOTOOLS_DRIVER_CUSTOM: i32 = 1 << 0;

#[derive(Clone)]
struct AndroidGpuConfig {
    files_dir: PathBuf,
    native_library_dir: PathBuf,
    panvk_selected: bool,
}

static CONFIG: OnceLock<AndroidGpuConfig> = OnceLock::new();

/// Supplies Android's private app directory and the extracted native-library directory.
pub fn configure(
    files_dir: PathBuf,
    native_library_dir: PathBuf,
    panvk_selected: bool,
) -> Result<()> {
    CONFIG
        .set(AndroidGpuConfig {
            files_dir,
            native_library_dir,
            panvk_selected,
        })
        .map_err(|_| anyhow::anyhow!("Android GPU driver configuration was already set"))
}

pub(crate) fn panvk_selected() -> bool {
    CONFIG.get().is_some_and(|config| config.panvk_selected)
}

type OpenLibVulkan = unsafe extern "C" fn(
    dlopen_flags: i32,
    feature_flags: i32,
    temporary_library_dir: *const libc::c_char,
    hook_library_dir: *const libc::c_char,
    custom_driver_dir: *const libc::c_char,
    custom_driver_name: *const libc::c_char,
    file_redirect_dir: *const libc::c_char,
    user_mapping_handle: *mut *mut c_void,
) -> *mut c_void;

#[link(name = "android")]
unsafe extern "C" {
    fn android_get_device_api_level() -> i32;
}

struct LoaderHandles {
    loader: *mut c_void,
    adrenotools: *mut c_void,
}

impl Drop for LoaderHandles {
    fn drop(&mut self) {
        unsafe {
            if !self.loader.is_null() { libc::dlclose(self.loader); }
            if !self.adrenotools.is_null() { libc::dlclose(self.adrenotools); }
        }
    }
}

/// Creates a wgpu Vulkan instance through AdrenoTools' custom-driver path.
pub(crate) fn panvk_instance(settings: &WgpuSettings) -> Result<wgpu::Instance> {
    let config = CONFIG
        .get()
        .context("Android GPU driver configuration is missing")?;
    ensure!(
        config.panvk_selected,
        "PanVK was not selected for this launch"
    );

    let api_level = unsafe { android_get_device_api_level() };
    ensure!(
        api_level >= 29,
        "PanVK requires Android API 29 or newer; this device reports API {api_level}"
    );

    let driver_dir = config.files_dir.join("gpu-drivers").join("panvk");
    fs::create_dir_all(&driver_dir).context("create the private PanVK driver directory")?;
    let driver_path = driver_dir.join(DRIVER_LIBRARY);
    // The upstream ICD package uses this relative RUNPATH for optional Android stubs.
    fs::create_dir_all(config.files_dir.join("android_stub"))
        .context("create PanVK's Android stub search directory")?;
    let bundled_driver = config.native_library_dir.join(DRIVER_LIBRARY);
    let marker = driver_dir.join(".cinnabar-driver-version");
    if !driver_path.is_file()
        || fs::read_to_string(&marker).ok().as_deref() != Some(DRIVER_VERSION)
    {
        ensure!(
            bundled_driver.is_file(),
            "the APK does not contain {DRIVER_LIBRARY}"
        );
        fs::copy(&bundled_driver, &driver_path).context("copy PanVK into private app storage")?;
        fs::write(&marker, DRIVER_VERSION).context("record the bundled PanVK version")?;
    }

    let adrenotools_path = config.native_library_dir.join(ADRENOTOOLS_LIBRARY);
    let adrenotools_path = CString::new(adrenotools_path.to_string_lossy().as_bytes())?;
    let native_library_dir = CString::new(
        format!("{}/", config.native_library_dir.display()).as_bytes(),
    )?;
    let custom_driver_dir = CString::new(format!("{}/", driver_dir.display()).as_bytes())?;

    let adrenotools_handle = unsafe {
        libc::dlopen(
            adrenotools_path.as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
    };
    if adrenotools_handle.is_null() {
        bail!(
            "could not load {ADRENOTOOLS_LIBRARY}: {}",
            dynamic_linker_error()
        );
    }

    let mut handles = LoaderHandles {
        loader: std::ptr::null_mut(),
        adrenotools: adrenotools_handle,
    };
    let open_symbol = unsafe {
        libc::dlsym(
            adrenotools_handle,
            c"adrenotools_open_libvulkan".as_ptr(),
        )
    };
    if open_symbol.is_null() {
        bail!("libadrenotools.so does not export adrenotools_open_libvulkan");
    }
    let open_libvulkan: OpenLibVulkan = unsafe { std::mem::transmute(open_symbol) };

    // This returns Android's Vulkan loader with its vendor-driver lookup hooked;
    // it is not the PanVK ICD handle itself.
    let loader_handle = unsafe {
        open_libvulkan(
            libc::RTLD_NOW,
            ADRENOTOOLS_DRIVER_CUSTOM,
            std::ptr::null(),
            native_library_dir.as_ptr(),
            custom_driver_dir.as_ptr(),
            c"libvulkan_panfrost.so".as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if loader_handle.is_null() {
        bail!(
            "AdrenoTools could not open the PanVK Vulkan loader: {}",
            dynamic_linker_error()
        );
    }
    handles.loader = loader_handle;

    let get_instance_proc_addr = unsafe {
        libc::dlsym(loader_handle, c"vkGetInstanceProcAddr".as_ptr())
    };
    if get_instance_proc_addr.is_null() {
        bail!("the AdrenoTools Vulkan loader does not export vkGetInstanceProcAddr");
    }

    let get_instance_proc_addr: vk::PFN_vkGetInstanceProcAddr =
        unsafe { std::mem::transmute(get_instance_proc_addr) };
    // SAFETY: AdrenoTools keeps the custom loader and its driver mapped until the
    // drop callback passed to wgpu-hal runs.
    let entry = unsafe {
        Entry::from_static_fn(ash::StaticFn {
            get_instance_proc_addr,
        })
    };

    let instance_api_version = unsafe { entry.try_enumerate_instance_version() }
        .context("query the PanVK Vulkan API version")?
        .unwrap_or(vk::API_VERSION_1_0);
    let requested_api_version = if instance_api_version < vk::API_VERSION_1_1 {
        vk::API_VERSION_1_0
    } else {
        vk::API_VERSION_1_3
    };
    let app_name = CString::new("Cinnapanvk")?;
    let app_info = vk::ApplicationInfo::default()
        .application_name(&app_name)
        .application_version(1)
        .engine_name(c"wgpu-hal")
        .engine_version(2)
        .api_version(requested_api_version);

    let extensions = wgpu::hal::vulkan::Instance::desired_extensions(
        &entry,
        instance_api_version,
        settings.instance_flags,
    )
    .context("query Vulkan extensions from PanVK")?;
    let extension_names = extensions
        .iter()
        .map(|extension| extension.as_ptr())
        .collect::<Vec<_>>();
    let create_info = vk::InstanceCreateInfo::default()
        .application_info(&app_info)
        .enabled_extension_names(&extension_names);
    let raw_instance = unsafe { entry.create_instance(&create_info, None) }
        .context("create the PanVK Vulkan instance")?;

    let loader_handle_address = handles.loader as usize;
    let adrenotools_handle_address = handles.adrenotools as usize;
    let instance_handle = raw_instance.handle().as_raw() as usize;
    let destroy_instance = entry.fp_v1_0().destroy_instance;
    handles.loader = std::ptr::null_mut();
    handles.adrenotools = std::ptr::null_mut();
    let drop_callback: wgpu::hal::DropCallback = Box::new(move || unsafe {
        // from_raw delegates instance destruction to this callback when it is present.
        destroy_instance(vk::Instance::from_raw(instance_handle as _), std::ptr::null());
        libc::dlclose(loader_handle_address as *mut c_void);
        libc::dlclose(adrenotools_handle_address as *mut c_void);
    });

    let hal_instance = unsafe {
        wgpu::hal::vulkan::Instance::from_raw(
            entry,
            raw_instance,
            instance_api_version,
            api_level as u32,
            None,
            extensions,
            settings.instance_flags,
            settings.instance_memory_budget_thresholds,
            false,
            Some(drop_callback),
        )
    }
    .context("wrap the PanVK instance in wgpu-hal")?;

    bevy::log::info!("Android Vulkan driver: Mesa PanVK {DRIVER_VERSION}");
    Ok(unsafe {
        wgpu::Instance::from_hal::<wgpu::hal::api::Vulkan>(hal_instance)
    })
}

fn dynamic_linker_error() -> String {
    let error = unsafe { libc::dlerror() };
    if error.is_null() {
        "no dynamic-linker detail was supplied".to_owned()
    } else {
        unsafe { std::ffi::CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    }
}
