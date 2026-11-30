//! GPU sensors: NVIDIA via NVML, AMD via ADLX (both ship with the driver), anything else
//! (Intel) via the Windows "GPU Engine" performance counters that Task Manager shows too.

use adlx_lite::{
    AdlxHelper, Gpu as AdlxGpu, GpuMetrics3, Interface, PerformanceMonitoringServices, ffi,
};
use nvml_wrapper::{
    Nvml,
    enum_wrappers::device::{Clock, TemperatureSensor},
};
use std::{collections::HashMap, ptr::null_mut};
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW,
};

#[derive(Default)]
pub struct Readings {
    pub load: Option<f64>,
    pub clock: Option<f64>,
    pub power: Option<f64>,
    pub temp: Option<f64>,
    pub fan_rpm: Option<f64>,
    pub fan_percent: Option<f64>,
    pub hotspot: Option<f64>,
    pub memory_clock: Option<f64>,
    /// In MiB.
    pub memory_used: Option<f64>,
    /// In volts.
    pub voltage: Option<f64>,
    pub board_power: Option<f64>,
}

pub enum Gpu {
    Nvidia(Box<Nvml>),
    Amd(Amd),
    Intel(Intel),
}

impl Gpu {
    pub fn open() -> Option<Self> {
        // shortcut: first GPU only (NVIDIA wins on mixed systems); add selection for multi-GPU rigs.
        if let Ok(nvml) = Nvml::init()
            && nvml.device_by_index(0).is_ok()
        {
            return Some(Self::Nvidia(Box::new(nvml)));
        }
        Amd::open()
            .map(Self::Amd)
            .or_else(|| Intel::open().map(Self::Intel))
    }

    pub fn read(&mut self) -> Readings {
        match self {
            Self::Nvidia(nvml) => {
                let Ok(d) = nvml.device_by_index(0) else {
                    return Readings::default();
                };
                Readings {
                    load: d.utilization_rates().ok().map(|u| u.gpu.into()),
                    clock: d.clock_info(Clock::Graphics).ok().map(Into::into),
                    power: d.power_usage().ok().map(|mw| f64::from(mw) / 1000.0),
                    temp: d.temperature(TemperatureSensor::Gpu).ok().map(Into::into),
                    fan_rpm: d.fan_speed_rpm(0).ok().map(Into::into),
                    fan_percent: d.fan_speed(0).ok().map(Into::into),
                    memory_clock: d.clock_info(Clock::Memory).ok().map(Into::into),
                    memory_used: d
                        .memory_info()
                        .ok()
                        .map(|m| m.used as f64 / f64::from(1 << 20)),
                    // NVML does not report these.
                    hotspot: None,
                    voltage: None,
                    board_power: None,
                }
            }
            Self::Amd(amd) => amd.read(),
            Self::Intel(intel) => Readings {
                load: intel.load(),
                ..Readings::default()
            },
        }
    }
}

/// GPU load from the "GPU Engine" counters. Needs no driver library, so it also covers Intel.
pub struct Intel {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl Intel {
    fn open() -> Option<Self> {
        let (mut query, counter) = (null_mut(), null_mut());
        let path: Vec<u16> = r"\GPU Engine(*)\Utilization Percentage"
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: valid out pointers and a NUL-terminated path; the query is closed in `drop`.
        unsafe {
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            // Owns the query from here on, so that every early return closes it.
            let mut this = Self { query, counter };
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut this.counter) != 0 {
                return None;
            }
            // Rate counters need a first sample; the first `load` then has a baseline.
            PdhCollectQueryData(query);
            Some(this)
        }
    }

    /// Busy share in percent of the busiest engine type (3D, compute, copy, ...), like Task
    /// Manager, summed over all processes. `None` until two samples exist.
    fn load(&mut self) -> Option<f64> {
        // SAFETY: the query handle is valid until `drop`.
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let (mut bytes, mut count) = (0u32, 0u32);
        // SAFETY: a null buffer asks for the required size.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                std::ptr::null_mut(),
            )
        };
        if status != PDH_MORE_DATA {
            return None;
        }
        // u64 elements keep the buffer aligned for the items.
        let mut buffer = vec![0u64; bytes as usize / 8 + 1];
        let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        // SAFETY: the buffer is at least `bytes` long.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                items,
            )
        };
        if status != 0 {
            return None;
        }
        // SAFETY: PDH wrote `count` items; each name is NUL-terminated inside the buffer.
        let samples = (0..count as usize).filter_map(|i| unsafe {
            let item = &*items.add(i);
            // 0 = valid data, 1 = new data.
            if item.FmtValue.CStatus > 1 {
                return None;
            }
            let name =
                std::slice::from_raw_parts(item.szName, (0..).find(|&n| *item.szName.add(n) == 0)?);
            Some((
                String::from_utf16_lossy(name),
                item.FmtValue.Anonymous.doubleValue,
            ))
        });
        busiest_engine(samples)
    }
}

impl Drop for Intel {
    fn drop(&mut self) {
        // SAFETY: the handle came from `PdhOpenQueryW` and is closed once.
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// Instance names look like `pid_123_luid_0x00000000_0x0000ABCD_phys_0_eng_0_engtype_3D`.
/// Sums per adapter and engine type, then takes the busiest engine type of the busiest adapter.
// shortcut: no DXGI adapter lookup; on a machine with several adapters (and no NVIDIA/AMD) the
// busiest one is reported. Match the LUID to the Intel adapter via DXGI if that is wrong.
fn busiest_engine(samples: impl Iterator<Item = (String, f64)>) -> Option<f64> {
    let mut sums: HashMap<(String, String), f64> = HashMap::new();
    for (name, value) in samples {
        let luid = name
            .split("_luid_")
            .nth(1)?
            .split("_phys_")
            .next()?
            .to_owned();
        let engine = name.rsplit("_engtype_").next()?.to_owned();
        *sums.entry((luid, engine)).or_default() += value;
    }
    sums.into_values()
        .reduce(f64::max)
        .map(|v| v.clamp(0.0, 100.0))
}

pub struct Amd {
    // Drop order matters: ADLX objects must be released before the helper terminates ADLX.
    gpu: AdlxGpu,
    monitoring: PerformanceMonitoringServices,
    _adlx: AdlxHelper,
}

impl Amd {
    fn open() -> Option<Self> {
        let adlx = AdlxHelper::new().ok()?;
        let monitoring = adlx.system().performance_monitoring_services().ok()?;
        // Prefer the discrete card over the iGPU.
        let gpu = adlx
            .system()
            .gpus()
            .ok()?
            .iter()
            .min_by_key(|g| g.type_().ok() != Some(ffi::ADLX_GPU_TYPE_GPUTYPE_DISCRETE))?;
        Some(Self {
            gpu,
            monitoring,
            _adlx: adlx,
        })
    }

    fn read(&self) -> Readings {
        let Ok(m) = self.monitoring.current_gpu_metrics(&self.gpu) else {
            return Readings::default();
        };
        Readings {
            load: m.usage().ok(),
            clock: m.clock_speed().ok().map(Into::into),
            power: m.power().ok(),
            temp: m.temperature().ok(),
            fan_rpm: m.fan_speed().ok().map(Into::into),
            // Fan percent needs ADLX 1.5; older drivers report n/a.
            fan_percent: m
                .cast::<GpuMetrics3>()
                .and_then(|m| m.fan_duty())
                .ok()
                .map(Into::into),
            hotspot: m.hotspot_temperature().ok(),
            memory_clock: m.vram_clock_speed().ok().map(Into::into),
            memory_used: m.vram().ok().map(Into::into),
            voltage: m.voltage().ok().map(|mv| f64::from(mv) / 1000.0),
            board_power: m.total_board_power().ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busiest_engine_sums_processes_and_takes_max_type() {
        let s = |n: &str, v| (format!("pid_{n}_luid_0x0_0x1_phys_0_eng_0_engtype_3D"), v);
        let copy = (
            "pid_1_luid_0x0_0x1_phys_0_eng_3_engtype_Copy".to_owned(),
            5.0,
        );
        let samples = vec![s("1", 20.0), s("2", 30.0), copy];
        assert_eq!(busiest_engine(samples.into_iter()), Some(50.0));
        assert_eq!(busiest_engine(std::iter::empty()), None);
    }

    #[test]
    #[ignore = "needs a GPU; run with --ignored"]
    fn gpu_reports_temperature() {
        let mut gpu = Gpu::open().expect("no supported GPU");
        let temp = gpu.read().temp.expect("no temperature");
        assert!((1.0..120.0).contains(&temp), "implausible: {temp}");
    }
}
