//! Prints which curated models each memory size would be offered.

use superviser_core::catalog::{Catalog, ContextTarget, FitOptions, format_context};
use superviser_core::hardware::{Hardware, model_budget, ram_budget};

fn main() {
    const GIB: u64 = 1 << 30;
    let catalog = Catalog::bundled();
    for total_gb in [8, 16, 24, 32, 36, 48, 64, 96, 128] {
        let total = total_gb * GIB;
        let hardware = Hardware { total_memory: total, vram_total: None, model_budget: model_budget(total, true, None), ram_budget: ram_budget(total, true), unified_memory: true, splash_supported: true, basalt_supported: false, os: "macos", arch: "aarch64" };
        let offers = catalog.offers(&hardware);
        let names: Vec<String> = offers
            .iter()
            .map(|o| {
                let cache = o.model.prompt_cache(&o.fit, hardware.ram_budget) as f64 / GIB as f64;
                format!("{}{} ({}, {:.1} GiB + {cache:.1} cache)", if o.recommended { "*" } else { "" }, o.model.name, format_context(o.fit.context), o.fit.required as f64 / GIB as f64)
            })
            .collect();
        println!("{total_gb:>3} GB Mac (budget {:.1} GiB): {}", hardware.model_budget as f64 / GIB as f64, if names.is_empty() { "nothing fits".into() } else { names.join(", ") });
        let picks: Vec<String> = Catalog::picks(&offers, total).iter().map(|p| format!("{:?}: {}", p.role, p.offer.model.name)).collect();
        if !picks.is_empty() {
            println!("{:>12}short list: {}", "", picks.join(", "));
        }
    }
    println!();
    for (vram_gb, ram_gb, target) in [(8, 32, ContextTarget::Standard64k), (16, 64, ContextTarget::Standard64k), (24, 64, ContextTarget::MaxNative)] {
        let pc = Hardware::discrete_pc(vram_gb * GIB, ram_gb * GIB);
        let offers = catalog.offers_with_options(&pc, FitOptions { context_target: target, ..FitOptions::default() });
        let names: Vec<String> = offers
            .iter()
            .map(|o| {
                let where_kv = if o.fit.kv_in_ram {
                    format!(", {:.1} GiB KV in RAM", o.fit.kv_ram_bytes as f64 / GIB as f64)
                } else {
                    String::new()
                };
                format!("{}{} ({}, {:.1} GiB VRAM{where_kv})", if o.recommended { "*" } else { "" }, o.model.name, format_context(o.fit.context), o.fit.required as f64 / GIB as f64)
            })
            .collect();
        println!("{vram_gb:>2} GB VRAM + {ram_gb:>2} GB RAM ({}): {}", target.short_label(), if names.is_empty() { "nothing fits".into() } else { names.join(", ") });
    }
    println!();
    for (vram_gb, ram_gb, target) in [(16, 64, ContextTarget::MaxNative), (32, 64, ContextTarget::MaxNative)] {
        let pc = Hardware::blackwell_pc(vram_gb * GIB, ram_gb * GIB);
        let offers = catalog.offers_with_options(&pc, FitOptions { context_target: target, ..FitOptions::default() });
        let basalt_names: Vec<String> = offers
            .iter()
            .filter(|o| o.model.format.is_basalt())
            .map(|o| {
                let offload = if o.fit.ram_offload_bytes > 0 {
                    format!(" + {:.1} GiB RAM offload", o.fit.ram_offload_bytes as f64 / GIB as f64)
                } else {
                    String::new()
                };
                format!("{} ({}, {:.1} GiB VRAM{offload})", o.model.name, format_context(o.fit.context), o.fit.required as f64 / GIB as f64)
            })
            .collect();
        println!("Blackwell {vram_gb:>2} GB VRAM + {ram_gb:>2} GB RAM Basalt ({}): {}", target.short_label(), if basalt_names.is_empty() { "nothing fits".into() } else { basalt_names.join(", ") });
    }
}
