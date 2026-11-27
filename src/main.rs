// SPDX-FileCopyrightText: 2026 René Kijewski <crates.io@k6i.de>
// SPDX-License-Identifier: Apache-2.0

#![doc = include_str!("../README.md")]

use std::io;
use std::mem::DropGuard;

use bitflags::bitflags;
use bytemuck::{Pod, Zeroable, bytes_of, bytes_of_mut};
use clap::Parser;
use nusb::transfer::{In, Interrupt};
use rustix::io::Errno;
use rustix::process::{getegid, geteuid, getgid, getuid};
use rustix::stdio::stdout;
use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
use rustix::thread::{
    UnshareFlags, clear_ambient_capability_set, set_no_new_privs, set_thread_gid, set_thread_uid,
    unshare_unsafe,
};
use tokio::io::AsyncReadExt;
use tracing_subscriber::util::SubscriberInitExt;
use uhid_virt::{Bus, CreateParams, UHIDDevice};

fn main() -> Result<(), Error> {
    let _termios_guard = tcgetattr(stdout()).ok().map(|termios| {
        DropGuard::new(termios, |termios| {
            let _: Result<(), Errno> = tcsetattr(stdout(), OptionalActions::Flush, &termios);
        })
    });

    let cli = Cli::parse();

    let filter = tracing_subscriber::EnvFilter::builder()
        .with_default_directive(tracing::level_filters::LevelFilter::WARN.into())
        .from_env()?;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .compact()
        .finish()
        .try_init()?;

    #[allow(unsafe_code)]
    unsafe { unshare_unsafe(UnshareFlags::FILES | UnshareFlags::FS | UnshareFlags::SYSVSEM) }
        .map_err(Error::Unshare)?;
    clear_ambient_capability_set().map_err(Error::AmbientCaps)?;
    set_no_new_privs(true).map_err(Error::NoNewPrivs)?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::Tokio)?
        .block_on(amain(cli))
}

async fn amain(_cli: Cli) -> Result<(), Error> {
    let mut input = nusb::list_devices()
        .await
        .map_err(Error::UsbList)?
        .find(|d| d.vendor_id() == VENDOR_ID && d.product_id() == PRODUCT_ID)
        .ok_or(Error::DeviceNotFound)?
        .open()
        .await
        .map_err(Error::UsbOpen)?
        .claim_interface(INTERFACE_IDX)
        .await
        .map_err(Error::UsbClaim)?
        .endpoint::<Interrupt, In>(ENDPOINT_INTR_IN)
        .map_err(Error::OpenEndpoint)?
        .reader(3 * size_of::<FrameIn>());

    let mut output = UHIDDevice::create(CreateParams {
        name: "Trust GXT 289 Movi".to_string(),
        phys: String::new(),
        uniq: String::new(),
        bus: Bus::USB,
        vendor: VENDOR_ID as _,
        product: PRODUCT_ID as _,
        version: PRODUCT_VERSION as _,
        country: 0,
        rd_data: FrameOut::RDESC.to_vec(),
    })
    .map_err(Error::UhidCreate)?;

    let uid = getuid();
    let gid = getgid();
    match (uid == geteuid(), gid == getegid()) {
        (false, false) => todo!(),
        (false, true) => set_thread_uid(uid).map_err(Error::Uid)?,
        (true, false) => set_thread_gid(gid).map_err(Error::Gid)?,
        (true, true) => {
            set_thread_uid(uid).map_err(Error::Uid)?;
            set_thread_gid(gid).map_err(Error::Gid)?;
        }
    }

    let mut frame_in = FrameIn::default();
    let mut last_frame_out = FrameOut::default();
    loop {
        if let Err(err) = input.read_exact(bytes_of_mut(&mut frame_in)).await {
            return if let io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionAborted =
                err.kind()
            {
                Ok(())
            } else {
                Err(Error::Read(err))
            };
        }

        if frame_in.unknown_zero != 0 || frame_in.length as usize != size_of_val(&frame_in) {
            continue;
        }

        let frame_out = FrameOut::new(&frame_in);
        output.write(bytes_of(&frame_out)).map_err(Error::Write)?;

        if frame_out != last_frame_out {
            last_frame_out = frame_out;
            tracing::info!(?frame_out);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Pod, Zeroable)]
#[repr(C, packed(1))]
struct FrameIn {
    unknown_zero: u8,
    length: u8,
    buttons: Buttons,
    brake: u8,
    gas: u8,
    steering: i16,
    unknown_pad: [u8; 12],
}

const _: () = if size_of::<FrameIn>() != 20 {
    panic!();
};

#[derive(Debug, Clone, Copy, PartialEq, Default, Pod, Zeroable)]
#[repr(C, packed(1))]
struct FrameOut {
    gas: u8,
    brake: u8,
    steering: i16,
    buttons: Buttons,
}

impl FrameOut {
    fn new(input: &FrameIn) -> Self {
        Self {
            gas: input.gas,
            brake: input.brake,
            steering: steering_hack(input.steering),
            buttons: Buttons::from_bits_truncate({ input.buttons }.bits()),
        }
    }
}

/// Removes the 10% "deadzone" in the center some games apply.
// TODO: make configurable
fn steering_hack(steering: i16) -> i16 {
    const NO_DEAD_ZONE: f32 = i16::MAX as f32 / 10.0;

    if (-200..200).contains(&steering) {
        return 0;
    }

    let steering = steering as f32;
    let steering = match steering < 0.0 {
        true => steering - NO_DEAD_ZONE,
        false => steering + NO_DEAD_ZONE,
    } * const { (i16::MAX as f32 - NO_DEAD_ZONE) / i16::MAX as f32 };
    (steering.round_ties_even() as i32).clamp(i16::MIN as _, i16::MAX as _) as i16
}

impl FrameOut {
    /// C.f. <https://www.usb.org/sites/default/files/hut1_21_0.pdf>,
    /// <https://eleccelerator.com/usbdescreqparser/.
    const RDESC: &[u8] = &[
        0x05, 0x01, // Usage Page (Generic Desktop Ctrls)
        0x09, 0x04, // Usage (Joystick)
        0xA1, 0x01, // Collection (Application)
        // Gas
        0x05, 0x02, // Usage Page (Sim Ctrls)
        0x09, 0xC4, // Usage (Accelerator)
        0x15, 0x00, // Logical Minimum (0)
        0x26, 0xFF, 0x00, // Logical Maximum (255)
        0x75, 0x08, // Report Size (8)
        0x95, 0x01, // Report Count (1)
        0x81, 0x06, // Input (Data,Var,Rel,No Wrap,Linear,Preferred State,No Null Position)
        // Brake
        0x05, 0x02, // Usage Page (Sim Ctrls)
        0x09, 0xC5, // Usage (Brake)
        0x15, 0x00, // Logical Minimum (0)
        0x26, 0xFF, 0x00, // Logical Maximum (255)
        0x75, 0x08, // Report Size (8)
        0x95, 0x01, // Report Count (1)
        0x81, 0x06, // Input (Data,Var,Rel,No Wrap,Linear,Preferred State,No Null Position)
        // Steering
        0x05, 0x02, // Usage Page (Sim Ctrls)
        0x09, 0xC8, // Usage (Steering)
        0x16, 0x00, 0x80, // Logical Minimum (-32768)
        0x26, 0xFF, 0x7F, // Logical Maximum (32767)
        0x75, 0x10, // Report Size (16)
        0x95, 0x01, // Report Count (1)
        0x81, 0x06, // Input (Data,Var,Rel,No Wrap,Linear,Preferred State,No Null Position)
        // Buttons
        0x05, 0x09, // Usage Page (Button)
        0x19, 0x01, // Usage Minimum (0x01)
        0x29, 0x10, // Usage Maximum (0x10)
        0x15, 0x00, // Logical Minimum (0)
        0x25, 0x01, // Logical Maximum (1)
        0x75, 0x01, // Report Size (1)
        0x95, 0x10, // Report Count (16)
        0x81, 0x02, // Input (Data,Var,Abs,No Wrap,Linear,Preferred State,No Null Position)
        // End Collection
        0xC0,
    ];
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Pod, Zeroable)]
    #[repr(C)]
    struct Buttons: u16 {
        const UP = 0x00_01;
        const DOWN = 0x00_02;
        const LEFT = 0x00_04;
        const RIGHT = 0x00_08;
        const MENU = 0x00_10;
        const COPY = 0x00_20;
        const LS = 0x00_40;
        const RS = 0x00_80;

        const LB = 0x01_00;
        const RB = 0x02_00;
        const HOME = 0x04_00;
        // unknown: 0x08_00
        const A = 0x10_00;
        const B = 0x20_00;
        const X = 0x40_00;
        const Y = 0x80_00;
    }
}

#[derive(Debug, Parser)]
#[command(version, about = ABOUT, long_about = LONG_ABOUT, propagate_version = true)]
struct Cli;

const LONG_ABOUT: &str = {
    let mut content = include_str!("../README.md").trim_ascii().as_bytes();
    let content = loop {
        content = match content {
            [] => unreachable!(),
            [b'\n', b'\n', content @ ..] => break content,
            [_, content @ ..] => content,
        };
    };
    match str::from_utf8(content) {
        Ok(result) => result,
        Err(_) => unreachable!(),
    }
};

const ABOUT: &str = {
    let mut content = LONG_ABOUT.as_bytes();
    let mut idx = 0;
    while idx < content.len() && content[idx] != b'\n' {
        idx += 1;
    }
    while content.len() > idx {
        content = match content {
            [content @ .., _] => content,
            _ => unreachable!(),
        };
    }
    match str::from_utf8(content) {
        Ok(result) => result,
        Err(_) => unreachable!(),
    }
};

#[derive(pretty_error_debug::Debug, thiserror::Error)]
enum Error {
    #[error("Could not set up tracing filter")]
    TracingEnv(#[from] tracing_subscriber::filter::FromEnvError),
    #[error("Could not set up tracing registry")]
    TracingInit(#[from] tracing_subscriber::util::TryInitError),
    #[error("Could not start tokio runtime.")]
    Tokio(#[source] io::Error),
    #[error("Could not list USB devices.")]
    UsbList(#[source] nusb::Error),
    #[error("Device not found.")]
    DeviceNotFound,
    #[error("Could not open USB device.")]
    UsbOpen(#[source] nusb::Error),
    #[error("Could not claim USB interface.")]
    UsbClaim(#[source] nusb::Error),
    #[error("Could not open USB interface endpoint.")]
    OpenEndpoint(#[source] nusb::Error),
    #[error("Could not create UHID device.")]
    UhidCreate(#[source] io::Error),
    #[error("Could not read from device.")]
    Read(#[source] io::Error),
    #[error("Could not write interpreted frame.")]
    Write(#[source] io::Error),
    #[error("Could not unshare files, filesystem, System V semaphores.")]
    Unshare(#[source] Errno),
    #[error("Could not clear capabilities from the ambient set.")]
    AmbientCaps(#[source] Errno),
    #[error("Could not deny new privileges.")]
    NoNewPrivs(#[source] Errno),
    #[error("Could not set effective UID.")]
    Uid(#[source] Errno),
    #[error("Could not set effective GID.")]
    Gid(#[source] Errno),
}

const VENDOR_ID: u16 = 0x145f;
const PRODUCT_ID: u16 = 0x0347;
const PRODUCT_VERSION: u16 = 0x0101;
const INTERFACE_IDX: u8 = 0;
const ENDPOINT_INTR_IN: u8 = 0x81;
