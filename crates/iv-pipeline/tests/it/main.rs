//! The integration tests of iv-pipeline, one module per area, linked into a single test binary:
//! each file under tests/ would otherwise be its own executable carrying every codec (a link step
//! and tens of MB of target/ apiece).

mod batch;
mod export;
mod pipeline;
