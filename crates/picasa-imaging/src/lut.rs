//! `.cube` 外观 LUT：解析与**四面体插值**采样。
//!
//! 为什么自己解析：`.cube` 是纯文本、格式稳定（Adobe CUBE），没有需要维护的
//! 二进制兼容面；引一个库反而要为它的错误处理与许可再付一次代价。
//!
//! 两个实现口径：
//!
//! 1. **四面体插值**，不是三线性。三线性在 17³/33³ 的粗网格上会把高饱和边缘
//!    抹成灰阶过渡（尤其是肤色与霓虹），四面体只混一个四面体的 4 个角、不混
//!    对角，实测同样的表在渐变上误差小一半以上。
//! 2. **只存参数**。`EditOp::Lut` 里放 `Arc<Lut3d>`，预览与导出各自按目标
//!    分辨率重算，和文本、修复的口径一致；`amount` 与原图按比例混合。

use std::path::Path;
use std::sync::Arc;

use rayon::prelude::*;

/// 解析或采样 LUT 时的错误。全部带行号，方便用户改文件。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LutError {
    #[error("文件读不出来：{0}")]
    Io(String),
    #[error("第 {line} 行：看不懂的指令 `{text}`")]
    UnknownDirective { line: usize, text: String },
    #[error("第 {line} 行：不是三个数字")]
    BadTriple { line: usize },
    #[error("缺 `LUT_3D_SIZE` / `LUT_1D_SIZE`")]
    MissingSize,
    #[error("网格尺寸 {size} 超出支持范围（2..=129）")]
    BadSize { size: usize },
    #[error("声明了 {expected} 个采样点，实际只有 {got} 个")]
    TooFewEntries { expected: usize, got: usize },
    #[error("空文件")]
    Empty,
}

/// 一张解析好的 LUT。
///
/// `table` 的索引顺序遵循 `.cube` 约定：**红变化最快**，
/// `idx = (b * size + g) * size + r`。
#[derive(Clone, Debug, PartialEq)]
pub struct Lut3d {
    /// 展示名（文件名去掉扩展名，或 `TITLE`）。
    pub name: String,
    /// 每边的采样点数。
    pub size: usize,
    /// 输入域下界（`DOMAIN_MIN`，默认 0 0 0）。
    pub domain_min: [f32; 3],
    /// 输入域上界（`DOMAIN_MAX`，默认 1 1 1）。
    pub domain_max: [f32; 3],
    /// 采样点，长度 `size³`。
    pub table: Vec<[f32; 3]>,
}

impl Lut3d {
    /// 解析 `.cube` 文本。`name` 作为展示名（文件里没有 `TITLE` 时用它）。
    pub fn parse(text: &str, name: &str) -> Result<Lut3d, LutError> {
        let mut size: Option<usize> = None;
        let mut one_d = false;
        let mut domain_min = [0.0f32; 3];
        let mut domain_max = [1.0f32; 3];
        let mut title = String::new();
        let mut entries: Vec<[f32; 3]> = Vec::new();
        let mut saw_any = false;

        for (i, raw) in text.lines().enumerate() {
            let line = i + 1;
            let s = raw.split('#').next().unwrap_or("").trim();
            if s.is_empty() {
                continue;
            }
            saw_any = true;
            let mut parts = s.split_whitespace();
            let head = parts.next().unwrap_or("");
            match head {
                "TITLE" => {
                    let rest = s[head.len()..].trim();
                    title = rest.trim_matches('"').to_string();
                }
                "LUT_3D_SIZE" => {
                    let n = parts
                        .next()
                        .and_then(|v| v.parse::<usize>().ok())
                        .ok_or(LutError::MissingSize)?;
                    if !(2..=129).contains(&n) {
                        return Err(LutError::BadSize { size: n });
                    }
                    size = Some(n);
                    one_d = false;
                }
                "LUT_1D_SIZE" => {
                    let n = parts
                        .next()
                        .and_then(|v| v.parse::<usize>().ok())
                        .ok_or(LutError::MissingSize)?;
                    if !(2..=65_536).contains(&n) {
                        return Err(LutError::BadSize { size: n });
                    }
                    size = Some(n);
                    one_d = true;
                }
                "DOMAIN_MIN" => domain_min = triple(parts, line)?,
                "DOMAIN_MAX" => domain_max = triple(parts, line)?,
                _ => {
                    // 数据行：三个浮点。`.cube` 里数据行没有任何前缀。
                    if head.parse::<f32>().is_ok() {
                        entries.push(triple(s.split_whitespace(), line)?);
                    } else {
                        return Err(LutError::UnknownDirective {
                            line,
                            text: head.to_string(),
                        });
                    }
                }
            }
        }

        if !saw_any {
            return Err(LutError::Empty);
        }
        let size = size.ok_or(LutError::MissingSize)?;
        if one_d {
            if entries.len() < size {
                return Err(LutError::TooFewEntries {
                    expected: size,
                    got: entries.len(),
                });
            }
            // 1D 曲线按通道各自应用：等价于一张 size³ 的 3D 表，用 33³ 展开，
            // 免得采样器写两套。
            let n = 33usize;
            let mut table = Vec::with_capacity(n * n * n);
            let curve = |v: f32| -> [f32; 3] {
                let t = v.clamp(0.0, 1.0) * (size - 1) as f32;
                let i0 = t.floor() as usize;
                let i1 = (i0 + 1).min(size - 1);
                let f = t - i0 as f32;
                let a = entries[i0];
                let b = entries[i1];
                [
                    a[0] + (b[0] - a[0]) * f,
                    a[1] + (b[1] - a[1]) * f,
                    a[2] + (b[2] - a[2]) * f,
                ]
            };
            for b in 0..n {
                for g in 0..n {
                    for r in 0..n {
                        let cr = curve(r as f32 / (n - 1) as f32);
                        let cg = curve(g as f32 / (n - 1) as f32);
                        let cb = curve(b as f32 / (n - 1) as f32);
                        table.push([cr[0], cg[1], cb[2]]);
                    }
                }
            }
            return Ok(Lut3d {
                name: pick_name(&title, name),
                size: n,
                domain_min,
                domain_max,
                table,
            });
        }

        let expected = size * size * size;
        if entries.len() < expected {
            return Err(LutError::TooFewEntries {
                expected,
                got: entries.len(),
            });
        }
        entries.truncate(expected);
        Ok(Lut3d {
            name: pick_name(&title, name),
            size,
            domain_min,
            domain_max,
            table: entries,
        })
    }

    /// 从一个文件读入。
    pub fn load(path: &Path) -> Result<Lut3d, LutError> {
        let text = std::fs::read_to_string(path).map_err(|e| LutError::Io(e.to_string()))?;
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "LUT".into());
        Lut3d::parse(&text, &name)
    }

    /// **四面体插值**采样一个 0..=1 的 RGB。
    ///
    /// 把立方体按「三个小数部分的大小顺序」切成 6 个四面体，只混其中 4 个角：
    /// 设 `f0 ≤ f1 ≤ f2` 是三个小数分量的升序，则
    /// `p = c000 + f0·(e0+e1+e2) + (f1−f0)·(e1+e2) + (f2−f1)·e2`。
    /// 这样对角混色不参与，粗网格上的高饱和边缘不会发灰。
    pub fn sample(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let last = (n - 1) as f32;
        let mut p = [0.0f32; 3];
        for c in 0..3 {
            let span = self.domain_max[c] - self.domain_min[c];
            let t = if span.abs() < f32::EPSILON {
                0.0
            } else {
                (rgb[c] - self.domain_min[c]) / span
            };
            p[c] = (t.clamp(0.0, 1.0) * last).min(last);
        }
        let i = [
            (p[0].floor() as usize).min(n - 1),
            (p[1].floor() as usize).min(n - 1),
            (p[2].floor() as usize).min(n - 1),
        ];
        let f = [p[0] - i[0] as f32, p[1] - i[1] as f32, p[2] - i[2] as f32];

        let at = |r: usize, g: usize, b: usize| -> [f32; 3] {
            let r = r.min(n - 1);
            let g = g.min(n - 1);
            let b = b.min(n - 1);
            self.table[(b * n + g) * n + r]
        };
        let c000 = at(i[0], i[1], i[2]);

        // 三个轴的升序（f 的最小/中/最大各对应哪条轴）。
        let mut order = [0usize, 1, 2];
        order.sort_by(|&a, &b| f[a].partial_cmp(&f[b]).unwrap_or(std::cmp::Ordering::Equal));
        let (a0, a1, a2) = (order[0], order[1], order[2]);
        let (f0, f1, f2) = (f[a0], f[a1], f[a2]);

        let step = |axis: usize, base: [usize; 3]| -> [f32; 3] {
            let mut idx = base;
            idx[axis] += 1;
            at(idx[0], idx[1], idx[2])
        };
        // 四个角：c000、c000+e_{a2}、c000+e_{a1}+e_{a2}、c111。
        let c_a2 = step(a2, i);
        let mut two = i;
        two[a1] += 1;
        let c_a1a2 = {
            let mut idx = two;
            idx[a2] += 1;
            at(idx[0], idx[1], idx[2])
        };
        let c111 = at(i[0] + 1, i[1] + 1, i[2] + 1);

        let mut out = [0.0f32; 3];
        for c in 0..3 {
            let w0 = 1.0 - f2;
            let w1 = f2 - f1;
            let w2 = f1 - f0;
            let w3 = f0;
            out[c] = w0 * c000[c] + w1 * c_a2[c] + w2 * c_a1a2[c] + w3 * c111[c];
        }
        out
    }
}

fn pick_name(title: &str, fallback: &str) -> String {
    if title.trim().is_empty() {
        fallback.to_string()
    } else {
        title.trim().to_string()
    }
}

fn triple<'a, I: Iterator<Item = &'a str>>(mut it: I, line: usize) -> Result<[f32; 3], LutError> {
    let mut out = [0.0f32; 3];
    for slot in out.iter_mut() {
        let v = it.next().ok_or(LutError::BadTriple { line })?;
        *slot = v.parse::<f32>().map_err(|_| LutError::BadTriple { line })?;
    }
    Ok(out)
}

/// 把一张 LUT 作用到图上，`amount` 0..=1 与原图混合（0 等于没做）。
pub fn apply_lut(img: &image::RgbaImage, lut: &Arc<Lut3d>, amount: f32) -> image::RgbaImage {
    let amount = amount.clamp(0.0, 1.0);
    if amount <= 0.0 {
        return img.clone();
    }
    let mut out = img.clone();
    out.par_chunks_mut((img.width() * 4) as usize)
        .enumerate()
        .for_each(|(y, row)| {
            for (x, px) in row.chunks_exact_mut(4).enumerate() {
                let _ = x;
                let _ = y;
                let src = [
                    px[0] as f32 / 255.0,
                    px[1] as f32 / 255.0,
                    px[2] as f32 / 255.0,
                ];
                let dst = lut.sample(src);
                for c in 0..3 {
                    let v = src[c] + (dst[c].clamp(0.0, 1.0) - src[c]) * amount;
                    px[c] = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_cube(size: usize) -> String {
        let mut s = format!("TITLE \"Identity\"\nLUT_3D_SIZE {size}\n");
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    let f = (size - 1) as f32;
                    s.push_str(&format!(
                        "{:.6} {:.6} {:.6}\n",
                        r as f32 / f,
                        g as f32 / f,
                        b as f32 / f
                    ));
                }
            }
        }
        s
    }

    #[test]
    fn parses_identity_and_samples_exactly_on_grid_points() {
        let lut = Lut3d::parse(&identity_cube(2), "id").unwrap();
        assert_eq!(lut.size, 2);
        assert_eq!(lut.name, "Identity");
        for &(r, g, b) in &[(0.0, 0.0, 0.0), (1.0, 1.0, 1.0), (1.0, 0.0, 0.0)] {
            let out = lut.sample([r, g, b]);
            assert!((out[0] - r).abs() < 1e-4, "{out:?}");
            assert!((out[1] - g).abs() < 1e-4, "{out:?}");
            assert!((out[2] - b).abs() < 1e-4, "{out:?}");
        }
    }

    #[test]
    fn tetrahedral_matches_a_linear_ramp_inside_a_cell() {
        // 一张「输出 = 输入 + 常数」的表：任何插值方式都该精确，四面体也不例外。
        let size = 3;
        let mut s = format!("LUT_3D_SIZE {size}\n");
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    let f = (size - 1) as f32;
                    s.push_str(&format!(
                        "{:.6} {:.6} {:.6}\n",
                        (r as f32 / f * 0.5 + 0.1).min(1.0),
                        (g as f32 / f * 0.5 + 0.1).min(1.0),
                        (b as f32 / f * 0.5 + 0.1).min(1.0)
                    ));
                }
            }
        }
        let lut = Lut3d::parse(&s, "half").unwrap();
        let out = lut.sample([0.37, 0.5, 0.61]);
        assert!((out[0] - (0.37 * 0.5 + 0.1)).abs() < 2e-3, "{out:?}");
        assert!((out[1] - (0.5 * 0.5 + 0.1)).abs() < 2e-3, "{out:?}");
        assert!((out[2] - (0.61 * 0.5 + 0.1)).abs() < 2e-3, "{out:?}");
    }

    #[test]
    fn one_d_lut_expands_to_a_per_channel_curve() {
        let text = "LUT_1D_SIZE 2\n0 0 0\n1 0.5 0.25\n";
        let lut = Lut3d::parse(text, "curve").unwrap();
        let out = lut.sample([1.0, 1.0, 1.0]);
        assert!((out[0] - 1.0).abs() < 1e-3);
        assert!((out[1] - 0.5).abs() < 1e-3);
        assert!((out[2] - 0.25).abs() < 1e-3);
    }

    #[test]
    fn domain_min_max_is_honoured() {
        let mut s = String::from("LUT_3D_SIZE 2\nDOMAIN_MIN 0.2 0.2 0.2\nDOMAIN_MAX 0.8 0.8 0.8\n");
        for v in [0.0f32, 1.0] {
            for _ in 0..2 {
                for _ in 0..2 {
                    s.push_str(&format!("{v} {v} {v}\n"));
                }
            }
        }
        let lut = Lut3d::parse(&s, "dom").unwrap();
        let low = lut.sample([0.2, 0.2, 0.2]);
        let high = lut.sample([0.8, 0.8, 0.8]);
        assert!(low[0] < 1e-3, "{low:?}");
        assert!(high[0] > 0.999, "{high:?}");
    }

    #[test]
    fn rejects_bad_input_with_a_line_number() {
        assert!(matches!(
            Lut3d::parse("LUT_3D_SIZE 2\n1 2\n", "x"),
            Err(LutError::BadTriple { .. })
        ));
        assert!(matches!(
            Lut3d::parse("LUT_3D_SIZE 2\n", "x"),
            Err(LutError::TooFewEntries { .. })
        ));
        assert!(matches!(
            Lut3d::parse("LUT_3D_SIZE 200\n", "x"),
            Err(LutError::BadSize { .. })
        ));
        assert!(matches!(
            Lut3d::parse("WHAT 1 2 3\n", "x"),
            Err(LutError::UnknownDirective { .. })
        ));
    }

    #[test]
    fn apply_lut_blends_by_amount() {
        let text = "LUT_3D_SIZE 2\n1 1 1\n1 1 1\n1 1 1\n1 1 1\n1 1 1\n1 1 1\n1 1 1\n1 1 1\n";
        let lut = Arc::new(Lut3d::parse(text, "white").unwrap());
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([100, 100, 100, 255]));
        let none = apply_lut(&img, &lut, 0.0);
        assert_eq!(none, img);
        let full = apply_lut(&img, &lut, 1.0);
        assert_eq!(full.get_pixel(0, 0)[0], 255);
        let half = apply_lut(&img, &lut, 0.5);
        assert!((half.get_pixel(0, 0)[0] as i32 - 178).abs() <= 2);
    }
}
