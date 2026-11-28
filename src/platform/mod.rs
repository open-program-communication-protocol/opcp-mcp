//! Everything that depends on the operating system, behind one interface.
//! The rest of the server is portable: MCP over standard input and output,
//! the tools and the inbox.
//!
//! Each platform module gives the same items:
//! - [`Caller`] and [`Handle`]: what the OPCP library of the platform tells
//!   of a sender and how it carries open files;
//! - [`User`]: the user of this process and of a sender, to admit only the
//!   same user;
//! - [`sender`]: what is told of a sender in `take`;
//! - [`handle_of`] and [`file_of`]: a file as a handle and back;
//! - [`inbox_dir`], [`create_private_dir`] and [`create_private_file`]: where
//!   received content is saved, readable only by the user;
//! - [`terminated`]: when the system asks the process to end.
//!
//! The OPCP library itself (`opcp_desktop`) is used directly elsewhere: it
//! is meant to give the same interface on every platform it implements.
//!
//! Today, Linux, the platform that opcp-lib implements.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(not(target_os = "linux"))]
compile_error!("opcp-mcp runs where opcp-lib does: today, Linux");
