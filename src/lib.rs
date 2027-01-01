//! `cai`: the root order contract and CLI over the signed `corbet-ai` letter crates.

pub use cai_m as m;
pub use caib as b;
pub use caie as e;
pub use caif;
pub use caih as h;
pub use caii as i;
pub use caio as o;
pub use caip as p;
pub use cais as s;
pub use caiu as u;

pub mod approval;
pub mod ask;
pub mod cases;
pub mod job;
mod job_files;
pub mod market;
pub mod passing;
pub mod prompt;
pub mod run;
pub mod start;
pub use caiu::table;
