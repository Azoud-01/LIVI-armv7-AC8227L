// SPDX-FileCopyrightText: 2025-2026 Lasse Heitgres
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms: see NOTICE

use std::sync::Mutex;
use std::time::Duration;

use nusb::descriptors::language_id::US_ENGLISH;
use nusb::{Device, DeviceId, MaybeFuture};

use crate::pipe::PhoneInfo;
use crate::usb_pipe::{await_carplay_configs, request_carplay_configs};
use crate::{APPLE_VID, CP_CONFIG, DEFAULT_CONFIG, Error};

const STRING_TIMEOUT: Duration = Duration::from_secs(1);

struct Phone {
    id: DeviceId,
    serial: String,
    device: Device,
}

struct Bus {
    phones: Vec<Phone>,
    refused: Vec<DeviceId>,
}

static BUS: Mutex<Bus> = Mutex::new(Bus {
    phones: Vec::new(),
    refused: Vec::new(),
});

fn serial_of(device: &Device) -> Option<String> {
    let index = device.device_descriptor().serial_number_string_index()?;
    device
        .get_string_descriptor(index, US_ENGLISH, STRING_TIMEOUT)
        .wait()
        .ok()
        .map(|s| s.trim_end_matches('\0').to_string())
        .filter(|s| !s.is_empty())
}

fn phones() -> Vec<(String, Device)> {
    let apple: Vec<_> = match nusb::list_devices().wait() {
        Ok(list) => list.filter(|d| d.vendor_id() == APPLE_VID).collect(),
        Err(e) => {
            eprintln!("[usbmux] list devices: {e}");
            Vec::new()
        }
    };
    let mut bus = BUS.lock().unwrap();
    bus.phones.retain(|p| apple.iter().any(|d| d.id() == p.id));
    bus.refused.retain(|id| apple.iter().any(|d| d.id() == *id));
    for info in apple {
        let id = info.id();
        if bus.phones.iter().any(|p| p.id == id) || bus.refused.contains(&id) {
            continue;
        }
        match info.open().wait() {
            Ok(device) => match serial_of(&device) {
                Some(serial) => bus.phones.push(Phone { id, serial, device }),
                None => bus.refused.push(id),
            },
            Err(e) => {
                eprintln!("[usbmux] {:?}: {e}", info.product_string());
                bus.refused.push(id);
            }
        }
    }
    bus.phones
        .iter()
        .map(|p| (p.serial.clone(), p.device.clone()))
        .collect()
}

fn info(serial: String, device: &Device) -> PhoneInfo {
    PhoneInfo {
        serial,
        num_configs: device.device_descriptor().num_configurations(),
        config_value: device
            .active_configuration()
            .ok()
            .map(|c| c.configuration_value()),
    }
}

pub fn open(serial: &str) -> Result<Device, Error> {
    phones()
        .into_iter()
        .find(|(s, _)| s == serial)
        .map(|(_, device)| device)
        .ok_or_else(|| Error::NotFound(serial.to_string()))
}

pub fn find_iphones() -> Vec<PhoneInfo> {
    phones()
        .into_iter()
        .map(|(serial, device)| info(serial, &device))
        .collect()
}

/// `struct usbdevfs_ioctl` from `linux/usbdevice_fs.h`.
#[repr(C)]
struct UsbfsIoctl {
    interface: libc::c_int,
    code: libc::c_int,
    data: *mut libc::c_void,
}

/// The descriptors this process already holds on Apple devices under `/dev/bus/usb`.
fn apple_usbfs_fds() -> Vec<libc::c_int> {
    let Ok(entries) = std::fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| std::fs::read_link(e.path()).is_ok_and(|p| p.starts_with("/dev/bus/usb")))
        .filter_map(|e| e.file_name().to_str()?.parse::<libc::c_int>().ok())
        .filter(|&fd| {
            let mut descriptor = [0u8; 18];
            // SAFETY: the buffer is 18 bytes long and pread leaves the file offset alone.
            let read = unsafe { libc::pread(fd, descriptor.as_mut_ptr().cast(), 18, 0) };
            read == 18 && u16::from_le_bytes([descriptor[8], descriptor[9]]) == APPLE_VID
        })
        .collect()
}

/// nusb compiles its detach call out on Android, and its claim-with-detach hands the driver back
/// when dropped, so usbfs is asked directly to disconnect whatever holds each interface.
fn release_kernel_drivers(device: &Device) {
    // _IO('U', 22)
    const USBDEVFS_DISCONNECT: libc::c_int = 0x5516;
    // _IOWR('U', 18, struct usbdevfs_ioctl), whose size differs between 32 and 64 bit.
    const USBDEVFS_IOCTL: u32 = 0xC000_5512 | ((size_of::<UsbfsIoctl>() as u32) << 16);

    let Ok(config) = device.active_configuration() else {
        return;
    };
    let interfaces: Vec<u8> = config.interfaces().map(|i| i.interface_number()).collect();
    for fd in apple_usbfs_fds() {
        for &number in &interfaces {
            let mut request = UsbfsIoctl {
                interface: number.into(),
                code: USBDEVFS_DISCONNECT,
                data: std::ptr::null_mut(),
            };
            // SAFETY: fd is an open usbfs descriptor and request outlives the call.
            let result =
                unsafe { libc::ioctl(fd, USBDEVFS_IOCTL as libc::Ioctl, &raw mut request) };
            if result >= 0 {
                eprintln!("[usbmux] released the kernel driver of interface {number}");
            }
        }
    }
}

pub fn ensure_carplay_config(serial: &str) -> Result<PhoneInfo, Error> {
    let device = open(serial)?;
    if device.device_descriptor().num_configurations() < CP_CONFIG {
        request_carplay_configs(&device)?;
        drop(device);
        await_carplay_configs(serial, || {
            open(serial).is_ok_and(|d| d.device_descriptor().num_configurations() >= CP_CONFIG)
        })?;
    }
    let device = open(serial)?;
    if info(serial.to_string(), &device).config_value != Some(CP_CONFIG) {
        // The kernel's USB audio and HID drivers hold the iPod interfaces of an iPhone, and the
        // kernel refuses to change the configuration while they do.
        release_kernel_drivers(&device);
        device
            .set_configuration(CP_CONFIG)
            .wait()
            .map_err(Error::usb(format!("set config {CP_CONFIG}")))?;
    }
    Ok(info(serial.to_string(), &device))
}

pub fn restore_default_config(serial: &str) {
    if let Ok(device) = open(serial) {
        release_kernel_drivers(&device);
        if let Err(e) = device.set_configuration(DEFAULT_CONFIG).wait() {
            eprintln!("[usbmux] set config {DEFAULT_CONFIG}: {e}");
        }
    }
}

pub fn reset(serial: &str) -> Result<(), Error> {
    open(serial)?
        .reset()
        .wait()
        .map_err(Error::usb("usb reset"))
}
