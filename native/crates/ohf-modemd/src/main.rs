//! `ohf-modemd` — Native Layer 2 modem daemon binary (Milestone 4.3).

fn main() {
    println!(
        "ohf-modemd {} (L1=0x{:02x}, L2=0x{:02x}, API=:{}, OHFT=:{})",
        env!("CARGO_PKG_VERSION"),
        ohf_phy::L1_HEADER_MAGIC_VER,
        ohf_l2::L2_MAGIC_VER,
        ohf_proto::DEFAULT_API_PORT,
        ohf_proto::DEFAULT_TELEMETRY_PORT,
    );
}
