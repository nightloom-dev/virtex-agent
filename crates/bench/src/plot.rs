//! Рисунки `soak` и `curve`: SVG своим кодом, без скриптов и подсказок. На каждом поле одна ось Y.

use std::fmt::Write as _;

const FIRST: &str = "#257de0";
const SECOND: &str = "#f47230";
const BARE: &str = "#c2c2c2";
const INK: &str = "#191919";
const MUTED: &str = "#666666";
const GRID: &str = "#e7e7e7";
const AXIS: &str = "#c2c2c2";

/// Точка кривой; `None` не рисуется.
pub(crate) struct Category {
    pub name: String,
    pub bare: bool,
    pub rps: f64,
    pub p50_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub sent: Option<f64>,
    pub whole: Option<f64>,
}

/// Область графика внутри рисунка и её ось Y: от `low` до `high`, у логарифмической — в десятичных логарифмах.
struct Panel {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    low: f64,
    high: f64,
    log: bool,
}

impl Panel {
    fn y_of(&self, value: f64) -> f64 {
        let v = if self.log { value.log10() } else { value };
        self.y + self.h - (v - self.low) / (self.high - self.low) * self.h
    }
}

struct Svg(String);

impl Svg {
    fn new(width: u32, height: u32) -> Self {
        Self(format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" \
             font-family='system-ui, -apple-system, \"Segoe UI\", sans-serif' font-size=\"11\">\n\
             <rect width=\"{width}\" height=\"{height}\" fill=\"#ffffff\"/>\n"
        ))
    }

    fn end(mut self) -> String {
        self.0.push_str("</svg>\n");
        self.0
    }

    fn put(&mut self, element: std::fmt::Arguments) {
        // Запись в String не падает.
        let _ = self.0.write_fmt(element);
        self.0.push('\n');
    }

    fn text(&mut self, x: f64, y: f64, anchor: &str, color: &str, text: &str) {
        self.put(format_args!(
            "<text x=\"{x:.1}\" y=\"{y:.1}\" text-anchor=\"{anchor}\" fill=\"{color}\">{text}</text>"
        ));
    }

    fn title(&mut self, x: f64, y: f64, text: &str) {
        self.put(format_args!("<text x=\"{x:.1}\" y=\"{y:.1}\" font-size=\"13\" fill=\"{INK}\">{text}</text>"));
    }

    fn legend(&mut self, x: f64, y: f64, color: &str, text: &str) {
        self.put(format_args!("<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"4\" fill=\"{color}\"/>", x + 4.0, y - 4.0));
        self.text(x + 12.0, y, "start", INK, text);
    }

    fn line(&mut self, from: (f64, f64), to: (f64, f64), color: &str) {
        let ((x1, y1), (x2, y2)) = (from, to);
        self.put(format_args!(
            "<line x1=\"{x1:.1}\" y1=\"{y1:.1}\" x2=\"{x2:.1}\" y2=\"{y2:.1}\" stroke=\"{color}\" stroke-width=\"1\"/>"
        ));
    }

    /// Сетка, подписи оси Y и ось X.
    fn frame(&mut self, p: &Panel, ticks: &[f64]) {
        for &tick in ticks {
            let y = p.y_of(tick);
            self.line((p.x, y), (p.x + p.w, y), GRID);
            self.text(p.x - 6.0, y + 4.0, "end", MUTED, &short(tick));
        }
        self.line((p.x, p.y + p.h), (p.x + p.w, p.y + p.h), AXIS);
    }

    /// Ломаная 2 px; под одиночной — заливка до оси.
    fn path(&mut self, p: &Panel, points: &[(f64, f64)], color: &str, fill: bool) {
        let Some((&(first, _), &(last, _))) = points.first().zip(points.last()) else { return };
        let line: Vec<String> = points.iter().map(|(x, y)| format!("{x:.1},{y:.1}")).collect();
        let line = line.join(" ");
        if fill {
            let floor = p.y + p.h;
            self.put(format_args!(
                "<polygon points=\"{first:.1},{floor:.1} {line} {last:.1},{floor:.1}\" fill=\"{color}\" fill-opacity=\"0.1\"/>"
            ));
        }
        self.put(format_args!("<polyline points=\"{line}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"2\"/>"));
    }

    fn dot(&mut self, x: f64, y: f64, color: &str) {
        self.put(format_args!(
            "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"5\" fill=\"{color}\" stroke=\"#ffffff\" stroke-width=\"2\"/>"
        ));
    }

    /// Столбик от нуля со скруглёнными верхними углами.
    fn bar(&mut self, p: &Panel, center: f64, width: f64, value: f64, color: &str) {
        let (top, floor) = (p.y_of(value), p.y + p.h);
        if floor - top <= 0.0 {
            return;
        }
        let r = 4.0_f64.min(width / 2.0).min(floor - top);
        let (left, right) = (center - width / 2.0, center + width / 2.0);
        self.put(format_args!(
            "<path d=\"M{left:.1} {floor:.1}V{:.1}Q{left:.1} {top:.1} {:.1} {top:.1}H{:.1}Q{right:.1} {top:.1} {right:.1} {:.1}V{floor:.1}Z\" fill=\"{color}\"/>",
            top + r,
            left + r,
            right - r,
            top + r
        ));
    }
}

/// Число на оси и у метки: три значащих цифры у малых, целое у больших.
fn short(value: f64) -> String {
    let digits = match value.abs() {
        v if v >= 100.0 || v == 0.0 => 0,
        v if v >= 10.0 => 1,
        v if v >= 1.0 => 2,
        v => (2.0 - v.log10().floor()) as usize,
    };
    let text = format!("{value:.digits$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
}

/// Круглый шаг (1, 2 или 5 на степень десяти), чтобы на `max` пришлось около четырёх делений.
fn step(max: f64) -> f64 {
    let raw = if max > 0.0 { max / 4.0 } else { 0.25 };
    let unit = 10f64.powf(raw.log10().floor());
    unit * [1.0, 2.0, 5.0, 10.0].into_iter().find(|m| m * unit >= raw).unwrap_or(10.0)
}

/// Линейная ось от нуля с круглым верхом и её деления.
fn linear(x: f64, y: f64, w: f64, h: f64, values: impl Iterator<Item = f64>) -> (Panel, Vec<f64>) {
    let max = values.fold(0.0, f64::max);
    let step = step(max);
    let n = if max > 0.0 { (max / step).ceil() as u32 } else { 4 };
    let ticks = (0..=n).map(|i| f64::from(i) * step).collect();
    (Panel { x, y, w, h, low: 0.0, high: f64::from(n) * step, log: false }, ticks)
}

/// `epochs` — отрезки линии времени эпохи: между ними минуты без эпох.
pub(crate) fn soak(minutes: f64, used: &[(f64, f64)], epochs: &[Vec<(f64, f64)>], closed: &[f64]) -> String {
    let (left, width, height) = (60.0, 660.0, 140.0);
    let total = minutes.ceil().max(1.0);
    let x_of = |minute: f64| left + minute / total * width;
    let every = step(total / 2.0).ceil();
    let mut svg = Svg::new(800, 600);
    let lines = [
        ("Pool space used, GiB", vec![used]),
        ("Epoch time, p50 of each minute, ms", epochs.iter().map(Vec::as_slice).collect()),
    ];
    for (i, (title, runs)) in lines.into_iter().enumerate() {
        let top = 40.0 + 190.0 * i as f64;
        let (panel, ticks) = linear(left, top, width, height, runs.iter().copied().flatten().map(|v| v.1));
        svg.title(left, top - 18.0, title);
        svg.frame(&panel, &ticks);
        for (n, values) in runs.iter().enumerate() {
            let points: Vec<(f64, f64)> = values.iter().map(|&(m, v)| (x_of(m.min(total)), panel.y_of(v))).collect();
            svg.path(&panel, &points, FIRST, true);
            let Some((&(x, y), &(_, value))) = points.last().zip(values.last()) else { continue };
            let end = n + 1 == runs.len();
            // Отрезок из одной точки линией не виден.
            if end || points.len() == 1 {
                svg.dot(x, y, FIRST);
            }
            if end {
                svg.text(x + 9.0, y + 4.0, "start", INK, &short(value));
            }
        }
    }
    let top = 420.0;
    let (panel, ticks) = linear(left, top, width, height, closed.iter().copied());
    svg.title(left, top - 18.0, "Time inside windows without guarantee, seconds of each minute");
    svg.frame(&panel, &ticks);
    let slot = width / total;
    let tallest = closed.iter().copied().fold(0.0, f64::max);
    let mut labelled = false;
    for (m, &value) in closed.iter().enumerate() {
        let center = x_of(m as f64 + 0.5);
        svg.bar(&panel, center, (slot - 2.0).clamp(1.0, 24.0), value, FIRST);
        // Подписан каждый столбик, пока число помещается; иначе — только самый высокий.
        if value > 0.0 && (slot >= 32.0 || (value >= tallest && !labelled)) {
            svg.text(center, panel.y_of(value) - 4.0, "middle", INK, &short(value));
            labelled = true;
        }
    }
    let mut minute = 0.0;
    while minute <= total {
        svg.text(x_of(minute), top + height + 16.0, "middle", MUTED, &short(minute));
        minute += every;
    }
    svg.text(left + width / 2.0, top + height + 32.0, "middle", MUTED, "minutes under load");
    svg.end()
}

pub(crate) fn curve(points: &[Category]) -> String {
    let (top, width, height) = (70.0, 240.0, 220.0);
    let mut svg = Svg::new(960, 340);
    let slot = width / points.len().max(1) as f64;
    let x_of = |panel: &Panel, i: usize| panel.x + slot * (i as f64 + 0.5);
    let categories = |svg: &mut Svg, panel: &Panel| {
        for (i, point) in points.iter().enumerate() {
            // «no protection» в одну строку не помещается.
            for (row, word) in point.name.splitn(if point.bare { 2 } else { 1 }, ' ').enumerate() {
                svg.text(x_of(panel, i), top + height + 16.0 + 13.0 * row as f64, "middle", MUTED, word);
            }
        }
    };

    let (panel, ticks) = linear(56.0, top, width, height, points.iter().map(|p| p.rps));
    svg.title(20.0, 24.0, "Throughput, requests/s");
    svg.frame(&panel, &ticks);
    for (i, point) in points.iter().enumerate() {
        let color = if point.bare { BARE } else { FIRST };
        svg.bar(&panel, x_of(&panel, i), (slot - 8.0).clamp(1.0, 24.0), point.rps, color);
        svg.text(x_of(&panel, i), panel.y_of(point.rps) - 4.0, "middle", INK, &format!("{:.0}", point.rps));
    }
    categories(&mut svg, &panel);

    let values = points.iter().flat_map(|p| [p.p50_ms, p.p99_ms]).flatten();
    let (panel, ticks) = linear(370.0, top, width, height, values);
    svg.title(334.0, 24.0, "Latency, ms");
    svg.legend(334.0, 44.0, FIRST, "p50");
    svg.legend(384.0, 44.0, SECOND, "p99");
    svg.frame(&panel, &ticks);
    let series = |of: fn(&Category) -> Option<f64>| -> Vec<(usize, f64)> {
        points.iter().enumerate().filter_map(|(i, p)| Some((i, of(p)?))).collect()
    };
    let pair = [(series(|p| p.p50_ms), FIRST), (series(|p| p.p99_ms), SECOND)];
    for (values, color) in &pair {
        // Точки без числа в ряду нет: на ней линия рвётся.
        for run in values.chunk_by(|a, b| a.0 + 1 == b.0) {
            let line: Vec<(f64, f64)> = run.iter().map(|&(i, v)| (x_of(&panel, i), panel.y_of(v))).collect();
            svg.path(&panel, &line, color, false);
            for (x, y) in line {
                svg.dot(x, y, color);
            }
        }
    }
    end_labels(&mut svg, &panel, &pair, |i| x_of(&panel, i));
    categories(&mut svg, &panel);

    let pair = [(series(|p| p.sent.filter(|v| *v > 0.0)), FIRST), (series(|p| p.whole.filter(|v| *v > 0.0)), SECOND)];
    let all = || pair.iter().flat_map(|(values, _)| values.iter().map(|v| v.1));
    let low = all().fold(f64::INFINITY, f64::min);
    let low = if low.is_finite() { low.log10().floor() } else { 0.0 };
    let high = all().fold(0.0, f64::max).log10().ceil().max(low + 1.0);
    let panel = Panel { x: 690.0, y: top, w: width, h: height, low, high, log: true };
    let ticks: Vec<f64> = (low as i32..=high as i32).map(|e| 10f64.powi(e)).collect();
    svg.title(654.0, 24.0, "Sent to the pool, MiB/s (log scale)");
    svg.legend(654.0, 44.0, FIRST, "sent");
    svg.legend(714.0, 44.0, SECOND, "if all memory were copied each epoch");
    svg.frame(&panel, &ticks);
    for (values, color) in &pair {
        for &(i, v) in values {
            svg.dot(x_of(&panel, i), panel.y_of(v), color);
        }
    }
    end_labels(&mut svg, &panel, &pair, |i| x_of(&panel, i));
    categories(&mut svg, &panel);
    svg.end()
}

/// Числа у последних точек двух рядов, каждое у своей точки; в одном столбце — не ближе строки друг к другу.
fn end_labels(svg: &mut Svg, panel: &Panel, pair: &[(Vec<(usize, f64)>, &str); 2], x_of: impl Fn(usize) -> f64) {
    let mut ends: Vec<(usize, f64, f64)> =
        pair.iter().filter_map(|(values, _)| values.last()).map(|&(i, v)| (i, panel.y_of(v), v)).collect();
    ends.sort_by(|a, b| a.1.total_cmp(&b.1));
    if let [upper, lower] = ends.as_mut_slice()
        && upper.0 == lower.0
    {
        let short_of = (13.0 - (lower.1 - upper.1)).max(0.0);
        upper.1 -= short_of / 2.0;
        lower.1 += short_of / 2.0;
    }
    for (i, y, value) in ends {
        svg.text(x_of(i) + 9.0, y + 4.0, "start", INK, &short(value));
    }
}
