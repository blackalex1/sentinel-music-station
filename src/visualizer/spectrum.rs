use rustfft::num_complex::Complex;
use rustfft::FftPlanner;

/// Анализатор спектра на основе быстрого преобразования Фурье (FFT)
pub struct SpectrumAnalyzer {
    fft_size: usize,
    num_bands: usize,
    planner: FftPlanner<f32>,
    window: Vec<f32>,
    smoothed_bands: Vec<f32>,
    decay_rate: f32,
    attack_rate: f32,
}

impl SpectrumAnalyzer {
    pub fn new(fft_size: usize, num_bands: usize) -> Self {
        let fft_size = fft_size.max(4);
        // Окно Ханна (Hann window) для сглаживания краев выборки сэмплов
        let window: Vec<f32> = (0..fft_size)
            .map(|i| {
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (fft_size - 1) as f32).cos())
            })
            .collect();

        Self {
            fft_size,
            num_bands,
            planner: FftPlanner::new(),
            window,
            smoothed_bands: vec![0.0; num_bands],
            decay_rate: 0.20,
            attack_rate: 0.65,
        }
    }

    /// Вычисление уровней частотных полос по PCM-сэмплам (возвращает нормализованные значения от 0.0 до 1.0)
    pub fn compute(&mut self, samples: &[f32]) -> Vec<f32> {
        if self.num_bands == 0 {
            return Vec::new();
        }
        if samples.len() < self.fft_size {
            // Если сэмплов недостаточно, плавно затухаем
            for b in self.smoothed_bands.iter_mut() {
                *b = (*b - self.decay_rate).max(0.0);
            }
            return self.smoothed_bands.clone();
        }

        // Берем последние fft_size сэмплов
        let start = samples.len() - self.fft_size;
        let mut buffer: Vec<Complex<f32>> = samples[start..]
            .iter()
            .zip(&self.window)
            .map(|(&s, &w)| Complex::new(s * w, 0.0))
            .collect();

        let fft = self.planner.plan_fft_forward(self.fft_size);
        fft.process(&mut buffer);

        // Получаем амплитуды спектра с правильной нормализацией на размер FFT
        let half = (self.fft_size / 2).max(2);
        let norm_factor = 2.0 / (self.fft_size as f32);
        let magnitudes: Vec<f32> = buffer[..half]
            .iter()
            .map(|c| c.norm() * norm_factor)
            .collect();

        // Логарифмически-перцептивное распределение для любого num_bands (4 для LED-экрана, 24 для TUI/матрицы)
        let mut current_bands = vec![0.0; self.num_bands];
        let max_bin_span = (half - 1) as f32;
        for (i, band_out) in current_bands.iter_mut().enumerate() {
            let frac0 = i as f32 / self.num_bands as f32;
            let frac1 = (i + 1) as f32 / self.num_bands as f32;

            let start_idx = 1 + (frac0.powf(2.1) * (max_bin_span - 1.0)).floor() as usize;
            let raw_end = 1 + (frac1.powf(2.1) * max_bin_span).ceil() as usize;
            let start_clamp = start_idx.min(half - 1);
            let end_clamp = raw_end.max(start_clamp + 1).min(half);
            let slice = &magnitudes[start_clamp..end_clamp];

            // Берем пиковое значение диапазона + долю среднего для выразительности
            let peak = slice.iter().fold(0.0f32, |acc, &x| acc.max(x));
            let avg: f32 = slice.iter().sum::<f32>() / slice.len() as f32;

            // Психоакустическая компенсация слуха: от 1.0 на басах до 3.2 на высоких частотах
            let center_frac = (frac0 + frac1) * 0.5;
            let freq_boost = 1.0 + 2.2 * center_frac;
            let val = (peak * 0.8 + avg * 0.2) * freq_boost;

            // Динамический диапазон в децибелах (от -54 dBFS до -12 dBFS)
            let db = 20.0 * (val + 1e-6).log10();
            *band_out = ((db + 54.0) / 42.0).clamp(0.0, 1.0);
        }

        // Плавная анимация сглаживания (Attack/Decay)
        for (smoothed, &current) in self.smoothed_bands.iter_mut().zip(&current_bands) {
            if current > *smoothed {
                *smoothed += (current - *smoothed) * self.attack_rate;
            } else {
                *smoothed += (current - *smoothed) * self.decay_rate;
            }
            *smoothed = smoothed.clamp(0.0, 1.0);
        }

        self.smoothed_bands.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spectrum_fills_all_24_bands() {
        let mut analyzer = SpectrumAnalyzer::new(1024, 24);
        let sample_rate = 44100.0f32;
        // Суммируем гармоники с шагом 800 Гц во всем слышимом диапазоне до 19.2 кГц
        let samples: Vec<f32> = (0..1024)
            .map(|i| {
                let t = i as f32 / sample_rate;
                let mut acc = 0.0f32;
                for h in 1..=24 {
                    let freq = 100.0 + (h as f32 - 1.0) * 800.0;
                    acc += (2.0 * std::f32::consts::PI * freq * t).sin();
                }
                acc / 24.0
            })
            .collect();

        let bands = analyzer.compute(&samples);
        assert_eq!(bands.len(), 24);
        assert!(bands.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
        let non_zero_upper = bands[4..].iter().filter(|&&v| v > 0.05).count();
        assert!(
            non_zero_upper >= 16,
            "ожидалось заполнение верхних полос выше индекса 3, получено ({} шт.): {:?}",
            non_zero_upper,
            bands
        );
        assert!(bands[22] > 0.05 || bands[23] > 0.05, "верхние ВЧ полосы должны реагировать: {:?}", bands);
    }

    #[test]
    fn test_spectrum_4_bands_and_short_input_decay() {
        let mut analyzer = SpectrumAnalyzer::new(512, 4);
        let samples: Vec<f32> = (0..512)
            .map(|i| (2.0 * std::f32::consts::PI * 500.0 * (i as f32) / 44100.0).sin())
            .collect();
        let active = analyzer.compute(&samples);
        assert_eq!(active.len(), 4);
        assert!(active.iter().any(|&v| v > 0.1));

        let decayed = analyzer.compute(&[0.0; 10]);
        assert_eq!(decayed.len(), 4);
    }
}
