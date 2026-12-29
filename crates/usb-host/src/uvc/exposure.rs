//! A camera's exposure time, by its own choice or the program's, through
//! its camera terminal's controls (UVC 1.5, 4.2.2.1).
//!
//! A camera can keep these without power. One left on manual at its
//! darkest gives a black picture until something sets it back.

use super::{Error, GET_CUR, SET_CUR, Terminal, Webcam, entity_request};
use crate::host::{Data, Host};
use crate::usb::Setup;

/// The camera terminal's controls (A.9.4).
const AE_MODE: u8 = 0x02;
const EXPOSURE_TIME_ABSOLUTE: u8 = 0x04;

const GET_MIN: u8 = 0x82;
const GET_MAX: u8 = 0x83;
const GET_RES: u8 = 0x84;

/// Auto-exposure modes, a bit each: time and iris by hand.
const MANUAL: u8 = 1;
/// Both by the camera.
const AUTO: u8 = 1 << 1;
/// Time by hand, iris by the camera.
const SHUTTER_PRIORITY: u8 = 1 << 2;
/// Time by the camera, iris by hand.
const APERTURE_PRIORITY: u8 = 1 << 3;

/// What [`Webcam::automatic_exposure`] found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Automatic {
    /// The camera set its exposure time itself already.
    Already,
    /// The time was set by hand; the camera took the request to set it
    /// itself.
    Set,
    /// The camera has no way to set it itself, or no control to ask for it.
    /// Nothing changed.
    Missing,
}

/// The exposure time [`Webcam::manual_exposure`] set, in 100 us units.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Manual {
    /// What the camera says it is now.
    pub time: u32,
    /// The shortest it takes.
    pub min: u32,
    /// The longest.
    pub max: u32,
}

impl Webcam {
    /// Have the camera set its exposure time itself, if that is set by hand.
    ///
    /// # Errors
    ///
    /// [`Error::Host`] when a request fails, [`Error::Control`] when an
    /// answer makes no sense. The camera is as it was then, unless it took
    /// the last request without saying so.
    pub fn automatic_exposure<H: Host>(&self, hc: &mut H) -> Result<Automatic, Error> {
        let Some(terminal) = self.camera.terminal else {
            return Ok(Automatic::Missing);
        };
        let [now] = self.read(hc, terminal, GET_CUR, AE_MODE)?;
        match now {
            AUTO | APERTURE_PRIORITY => return Ok(Automatic::Already),
            MANUAL | SHUTTER_PRIORITY => {}
            _ => return Err(Error::Control),
        }
        let Some(mode) = self.mode(hc, terminal, [AUTO, APERTURE_PRIORITY])? else {
            return Ok(Automatic::Missing);
        };
        self.write(hc, terminal, AE_MODE, [mode])?;
        Ok(Automatic::Set)
    }

    /// Fix the camera's exposure at `time`, in 100 us units, or the nearest
    /// it takes. Automatic exposure can stretch a frame past its interval in
    /// dim light, which lowers the frame rate. `None`, and nothing changed,
    /// when the camera has no such control.
    ///
    /// # Errors
    ///
    /// [`Error::Host`] when a request fails, [`Error::Control`] when an
    /// answer makes no sense. The camera may be on manual exposure then, at
    /// this time or the one it had: [`Webcam::automatic_exposure`] can undo
    /// that, if the camera still answers.
    pub fn manual_exposure<H: Host>(&self, hc: &mut H, time: u32) -> Result<Option<Manual>, Error> {
        let Some(terminal) = self.camera.terminal.filter(Terminal::has_time) else {
            return Ok(None);
        };
        // Every question before the first change.
        let Some(mode) = self.mode(hc, terminal, [MANUAL, SHUTTER_PRIORITY])? else {
            return Ok(None);
        };
        let mut read = |request| {
            self.read(hc, terminal, request, EXPOSURE_TIME_ABSOLUTE)
                .map(u32::from_le_bytes)
        };
        let (min, max) = (read(GET_MIN)?, read(GET_MAX)?);
        if min > max {
            return Err(Error::Control);
        }
        self.write(hc, terminal, AE_MODE, [mode])?;
        let time = time.clamp(min, max).to_le_bytes();
        self.write(hc, terminal, EXPOSURE_TIME_ABSOLUTE, time)?;
        let now = self.read(hc, terminal, GET_CUR, EXPOSURE_TIME_ABSOLUTE)?;
        Ok(Some(Manual {
            time: u32::from_le_bytes(now),
            min,
            max,
        }))
    }

    /// The first of `wanted` that is among the modes the camera has.
    fn mode<H: Host>(
        &self,
        hc: &mut H,
        terminal: Terminal,
        wanted: [u8; 2],
    ) -> Result<Option<u8>, Error> {
        let [modes] = self.read(hc, terminal, GET_RES, AE_MODE)?;
        Ok(wanted.into_iter().find(|mode| modes & mode != 0))
    }

    /// What `request` says of a control of `N` bytes: all of them.
    fn read<H: Host, const N: usize>(
        &self,
        hc: &mut H,
        terminal: Terminal,
        request: u8,
        selector: u8,
    ) -> Result<[u8; N], Error> {
        let mut answer = [0; N];
        let setup = self.ask::<N>(terminal, request, selector);
        let got = hc.control(self.target(), &setup, Data::In(&mut answer))?;
        if got == N {
            Ok(answer)
        } else {
            Err(Error::Control)
        }
    }

    fn write<H: Host, const N: usize>(
        &self,
        hc: &mut H,
        terminal: Terminal,
        selector: u8,
        bytes: [u8; N],
    ) -> Result<(), Error> {
        let setup = self.ask::<N>(terminal, SET_CUR, selector);
        let _ = hc.control(self.target(), &setup, Data::Out(&bytes))?;
        Ok(())
    }

    const fn ask<const N: usize>(&self, terminal: Terminal, request: u8, selector: u8) -> Setup {
        entity_request(
            request,
            selector,
            terminal.id,
            self.camera.control,
            N as u16,
        )
    }
}
