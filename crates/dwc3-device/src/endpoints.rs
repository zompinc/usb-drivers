//! The controller as usb-function's [`Endpoints`], so classes written on
//! that trait run on it. Each method is the controller's own.

use usb_function::{Endpoints, Failed};

use crate::controller::Controller;
use crate::{Clock, Dma, Error, Registers};

impl<R: Registers, D: Dma, C: Clock> Endpoints for Controller<R, D, C> {
    type Error = Error;

    fn write(&mut self, address: u8, bytes: &[u8]) -> Result<usize, Failed<usize, Error>> {
        Self::write(self, address, bytes)
    }

    fn read(&mut self, address: u8, bytes: &mut [u8]) -> Result<usize, Failed<usize, Error>> {
        Self::read(self, address, bytes)
    }

    fn pending(&self, address: u8) -> usize {
        Self::pending(self, address)
    }

    fn set_zero_length_packets(&mut self, address: u8, on: bool) {
        Self::set_zero_length_packets(self, address, on);
    }

    fn iso_write(&mut self, address: u8, packet: &[u8]) -> Result<bool, Failed<bool, Error>> {
        Self::iso_write(self, address, packet)
    }

    fn iso_space(&self, address: u8) -> usize {
        Self::iso_space(self, address)
    }

    fn iso_read(
        &mut self,
        address: u8,
        bytes: &mut [u8],
    ) -> Result<Option<usize>, Failed<Option<usize>, Error>> {
        Self::iso_read(self, address, bytes)
    }
}
