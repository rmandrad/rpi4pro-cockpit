//! Temperatures, fan, input power, regulators.
use super::fs::Fs;
use serde::Serialize;

#[derive(Serialize, Clone, Default, Debug)]
pub struct Zone {
    pub name: String,
    pub temp: f64,
    /// (type, temperature) of each trip point
    pub trips: Vec<(String, f64)>,
}

pub fn zones(fs: &Fs) -> Vec<Zone> {
    let base = "/sys/class/thermal";
    fs.list(base)
        .into_iter()
        .filter(|n| n.starts_with("thermal_zone"))
        .filter_map(|n| {
            let d = format!("{base}/{n}");
            let temp = fs.num::<f64>(&format!("{d}/temp"))? / 1000.0;
            let mut trips: Vec<(String, f64)> = (0..)
                .map_while(|i| {
                    let t = fs.num::<f64>(&format!("{d}/trip_point_{i}_temp"))?;
                    Some((fs.text(&format!("{d}/trip_point_{i}_type")).unwrap_or_default(), t / 1000.0))
                })
                .collect();
            trips.sort_by(|a, b| a.1.total_cmp(&b.1));
            Some(Zone { name: fs.text(&format!("{d}/type")).unwrap_or(n), temp, trips })
        })
        .collect()
}

/// The pwm-fan header. It has no tachometer on this board, so duty is all there is: a stalled
/// fan cannot be told from a running one.
#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Fan {
    pub duty_pct: Option<f64>,
    pub level: Option<u32>,
    pub max_level: Option<u32>,
    pub rpm: Option<u32>,
}

pub fn fan(fs: &Fs) -> Option<Fan> {
    let hw = "/sys/class/hwmon";
    let dir = fs.list(hw).into_iter().map(|h| format!("{hw}/{h}")).find(|d| fs.text(&format!("{d}/name")).as_deref() == Some("pwmfan"));
    let cool = "/sys/class/thermal";
    let cdev = fs
        .list(cool)
        .into_iter()
        .filter(|n| n.starts_with("cooling_device"))
        .map(|n| format!("{cool}/{n}"))
        .find(|d| fs.text(&format!("{d}/type")).is_some_and(|t| t.contains("fan")));
    if dir.is_none() && cdev.is_none() {
        return None;
    }
    Some(Fan {
        duty_pct: dir.as_ref().and_then(|d| fs.num::<f64>(&format!("{d}/pwm1"))).map(|v| (v / 2.55).round()),
        rpm: dir.as_ref().and_then(|d| fs.num(&format!("{d}/fan1_input"))),
        level: cdev.as_ref().and_then(|d| fs.num(&format!("{d}/cur_state"))),
        max_level: cdev.as_ref().and_then(|d| fs.num(&format!("{d}/max_state"))),
    })
}

#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Chip {
    /// stable id used in history series names
    pub id: String,
    pub label: String,
    pub temp: Option<f64>,
    pub volt: Option<f64>,
    pub bias_ma: Option<f64>,
    /// optical power in dBm
    pub tx_dbm: Option<f64>,
    pub rx_dbm: Option<f64>,
    /// names of asserted `*_alarm` attributes
    pub alarms: Vec<String>,
}

/// What an hwmon chip is on this board: (series id, label). The driver names are from the 7.3
/// tree: sfp.c (cage node name), as21xxx.c (MDIO device name), mt7996/init.c, nvme hwmon.
fn identify(name: &str, device: &str) -> Option<(String, String)> {
    if name == "sfp1" || name == "sfp_lan" {
        return Some(("sfp1".into(), "SFP1 module (LAN)".into()));
    }
    if name == "sfp2" || name == "sfp_wan" {
        return Some(("sfp2".into(), "SFP2 module (WAN)".into()));
    }
    if let Some(addr) = device.rsplit_once(':').filter(|(bus, _)| bus.contains("mdio")).map(|x| x.1) {
        return match addr {
            "18" => Some(("phy-lan".into(), "10G PHY, LAN (AS21xxx)".into())),
            "1c" => Some(("phy-wan".into(), "10G PHY, WAN (AS21xxx)".into())),
            a => Some((format!("phy-{a}"), format!("PHY at MDIO {a}"))),
        };
    }
    if let Some(r) = name.strip_prefix("mt7996_") {
        let band = r.rsplit_once('.').map_or(r, |x| x.1);
        return Some((format!("wifi-{r}"), format!("Wi-Fi radio {band}")));
    }
    if name == "nvme" {
        return Some((format!("nvme-{device}"), format!("NVMe {device}")));
    }
    None
}

fn dbm(microwatt: f64) -> f64 {
    // the modules resolve 0.1 uW; a dark receiver reads 0
    ((10.0 * (microwatt.max(0.1) / 1000.0).log10()) * 100.0).round() / 100.0
}

pub fn chips(fs: &Fs) -> Vec<Chip> {
    let base = "/sys/class/hwmon";
    let mut out = vec![];
    for h in fs.list(base) {
        let d = format!("{base}/{h}");
        let name = fs.text(&format!("{d}/name")).unwrap_or_default();
        let dev = fs.link_name(&format!("{d}/device")).unwrap_or_default();
        let Some((id, label)) = identify(&name, &dev) else { continue };
        let num = |f: &str| fs.num::<f64>(&format!("{d}/{f}"));
        // sfp.c: power1 = transmit, power2 = receive, in microwatts
        out.push(Chip {
            id,
            label,
            temp: num("temp1_input").map(|v| (v / 100.0).round() / 10.0),
            volt: num("in0_input").map(|v| v / 1000.0),
            bias_ma: num("curr1_input"),
            tx_dbm: num("power1_input").map(dbm),
            rx_dbm: num("power2_input").map(dbm),
            alarms: fs.list(&d).into_iter().filter(|f| f.ends_with("_alarm") && num(f) == Some(1.0)).collect(),
        });
    }
    out
}

/// The INA226 supply monitor. The driver used here is the IIO one (`CONFIG_INA2XX_ADC`).
#[derive(Serialize, Clone, Default, Debug, PartialEq)]
pub struct Power {
    pub volts: f64,
    pub amps: f64,
    pub watts: f64,
    pub shunt_mohm: f64,
    /// false while the shunt value is only the driver's default: amps and watts then scale with a
    /// resistor value nobody has confirmed (the voltage does not depend on it)
    pub calibrated: bool,
}

pub fn power(fs: &Fs, shunt_override_mohm: Option<f64>) -> Option<Power> {
    let base = "/sys/bus/iio/devices";
    let d = fs.list(base).into_iter().map(|n| format!("{base}/{n}")).find(|d| fs.text(&format!("{d}/name")).as_deref() == Some("ina226"))?;
    // raw * scale is in mV
    let mv = |ch: &str| Some(fs.num::<f64>(&format!("{d}/{ch}_raw"))? * fs.num::<f64>(&format!("{d}/{ch}_scale"))?);
    let volts = mv("in_voltage1")? / 1000.0;
    let shunt_mv = mv("in_voltage0")?;
    let driver_mohm = fs.num::<f64>(&format!("{d}/in_shunt_resistor")).map_or(10.0, |ohm| ohm * 1000.0);
    let in_dt = fs.exists(&format!("{d}/of_node/shunt-resistor"));
    let mohm = shunt_override_mohm.unwrap_or(driver_mohm);
    let amps = shunt_mv / mohm;
    let r = |x: f64| (x * 1000.0).round() / 1000.0;
    Some(Power { volts: r(volts), amps: r(amps), watts: r(volts * amps), shunt_mohm: mohm, calibrated: shunt_override_mohm.is_some() || in_dt })
}

/// The device tree lists an INA226 but no driver holds it: the probe failed, normally because the
/// chip does not answer ("ina2xx_adc 3-0040: error configuring the device"), i.e. it is not fitted.
pub fn power_monitor_silent(fs: &Fs) -> bool {
    let base = "/sys/bus/i2c/devices";
    fs.list(base).iter().any(|d| fs.text(&format!("{base}/{d}/name")).as_deref() == Some("ina226") && !fs.exists(&format!("{base}/{d}/driver")))
}

pub fn regulators(fs: &Fs) -> Vec<(String, f64)> {
    let base = "/sys/class/regulator";
    fs.list(base)
        .into_iter()
        .filter_map(|r| {
            let uv = fs.num::<f64>(&format!("{base}/{r}/microvolts"))?;
            Some((fs.text(&format!("{base}/{r}/name"))?, uv / 1e6))
        })
        .filter(|(n, _)| n != "regulator-dummy")
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::fs::fixture::Tree;
    use super::*;

    #[test]
    fn cpu_zone_with_trips_in_order() {
        let t = Tree::new("zone");
        let z = "sys/class/thermal/thermal_zone0";
        t.file(&format!("{z}/type"), "cpu-thermal\n").file(&format!("{z}/temp"), "51234\n");
        for (i, (ty, v)) in [("critical", 125000), ("hot", 120000), ("active", 40000)].iter().enumerate() {
            t.file(&format!("{z}/trip_point_{i}_type"), ty).file(&format!("{z}/trip_point_{i}_temp"), &v.to_string());
        }
        let v = zones(&t.fs());
        assert_eq!(v[0].temp, 51.234);
        assert_eq!(v[0].trips.iter().map(|t| t.1).collect::<Vec<_>>(), [40.0, 120.0, 125.0]);
    }

    #[test]
    fn fan_level_and_duty() {
        let t = Tree::new("fan");
        assert_eq!(fan(&t.fs()), None);
        t.file("sys/class/hwmon/hwmon1/name", "pwmfan\n").file("sys/class/hwmon/hwmon1/pwm1", "80\n");
        t.file("sys/class/thermal/cooling_device0/type", "pwm-fan\n").file("sys/class/thermal/cooling_device0/cur_state", "1\n").file("sys/class/thermal/cooling_device0/max_state", "3\n");
        assert_eq!(fan(&t.fs()), Some(Fan { duty_pct: Some(31.0), level: Some(1), max_level: Some(3), rpm: None }));
    }

    #[test]
    fn hwmon_chips_are_named_after_the_board() {
        let t = Tree::new("hwmon");
        let h = "sys/class/hwmon";
        t.file(&format!("{h}/hwmon0/name"), "cpu_thermal\n");
        t.file(&format!("{h}/hwmon2/name"), "mdio_bus:1c\n").link(&format!("{h}/hwmon2/device"), "../../../mdio-bus:1c").file(&format!("{h}/hwmon2/temp1_input"), "61250\n");
        t.file(&format!("{h}/hwmon3/name"), "sfp2\n").link(&format!("{h}/hwmon3/device"), "../../../sfp2");
        t.file(&format!("{h}/hwmon3/power1_input"), "500\n").file(&format!("{h}/hwmon3/power2_input"), "0\n").file(&format!("{h}/hwmon3/power2_lcrit_alarm"), "1\n").file(&format!("{h}/hwmon3/power1_min_alarm"), "0\n");
        t.file(&format!("{h}/hwmon4/name"), "mt7996_phy0.1\n").file(&format!("{h}/hwmon4/temp1_input"), "55000\n");
        let c = chips(&t.fs());
        assert_eq!(c.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["phy-wan", "sfp2", "wifi-phy0.1"]);
        assert_eq!(c[0].temp, Some(61.3));
        assert_eq!((c[1].tx_dbm, c[1].rx_dbm), (Some(-3.01), Some(-40.0)));
        assert_eq!(c[1].alarms, ["power2_lcrit_alarm"]);
    }

    #[test]
    fn ina226_listed_but_silent() {
        let t = Tree::new("ina-dead");
        assert!(!power_monitor_silent(&t.fs()), "not in the device tree at all");
        t.file("sys/bus/i2c/devices/3-0040/name", "ina226\n");
        assert!(power_monitor_silent(&t.fs()) && power(&t.fs(), None).is_none());
        t.file("sys/bus/i2c/devices/3-0040/driver/bind", "");
        assert!(!power_monitor_silent(&t.fs()));
    }

    #[test]
    fn ina226_through_iio() {
        let t = Tree::new("ina");
        let d = "sys/bus/iio/devices/iio:device0";
        t.file(&format!("{d}/name"), "ina226\n").file(&format!("{d}/in_shunt_resistor"), "0.010000000\n");
        t.file(&format!("{d}/in_voltage0_raw"), "4000\n").file(&format!("{d}/in_voltage0_scale"), "0.002500000\n");
        t.file(&format!("{d}/in_voltage1_raw"), "9600\n").file(&format!("{d}/in_voltage1_scale"), "1.250000000\n");
        let p = power(&t.fs(), None).unwrap();
        assert_eq!((p.volts, p.amps, p.watts, p.calibrated), (12.0, 1.0, 12.0, false));
        let p = power(&t.fs(), Some(5.0)).unwrap();
        assert_eq!((p.amps, p.watts, p.calibrated), (2.0, 24.0, true), "half the shunt, twice the current");
    }
}
