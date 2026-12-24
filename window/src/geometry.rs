//! Contas de posição do espelho, sem nada do sistema.
#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    pub fn right(&self) -> i32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

/// Onde a imagem `image` aparece numa área `view`: proporção mantida e centralizada, sem ampliar além de 1:1
/// quando só sobra espaço (texto ampliado fica borrado).
pub fn fit(view: (i32, i32), image: (i32, i32)) -> Area {
    let (vw, vh) = (view.0.max(1) as f64, view.1.max(1) as f64);
    let (iw, ih) = (image.0.max(1) as f64, image.1.max(1) as f64);
    let scale = (vw / iw).min(vh / ih).min(1.0);
    let (width, height) = (((iw * scale).round() as i32).max(1), ((ih * scale).round() as i32).max(1));
    Area { x: (view.0 - width).max(0) / 2, y: (view.1 - height).max(0) / 2, width, height }
}

/// Ponto da área do espelho em pixels da imagem, preso às bordas dela.
pub fn to_image(point: (i32, i32), view: (i32, i32), image: (i32, i32)) -> (i32, i32) {
    let area = fit(view, image);
    let axis = |p: i32, origin: i32, size: i32, full: i32| {
        (((p - origin) as i64 * full as i64 / size as i64) as i32).clamp(0, (full - 1).max(0))
    };
    (axis(point.0, area.x, area.width, image.0), axis(point.1, area.y, area.height, image.1))
}

/// Traz `window` para dentro de `work`, reduzindo se não couber: o clique só alcança o que está na tela.
pub fn inside(window: Area, work: Area) -> Area {
    let (width, height) = (window.width.min(work.width), window.height.min(work.height));
    Area {
        x: window.x.clamp(work.x, work.right() - width),
        y: window.y.clamp(work.y, work.bottom() - height),
        width,
        height,
    }
}

/// Parte de um popup em `popup` que cai sobre a janela `base`: (destino na imagem, recorte no popup).
// shortcut: menu que passa da borda da janela aparece cortado; mandar cada popup como imagem própria se incomodar.
pub fn overlay(popup: Area, base: Area) -> Option<((i32, i32), Area)> {
    let (left, top) = (popup.x.max(base.x), popup.y.max(base.y));
    let (right, bottom) = (popup.right().min(base.right()), popup.bottom().min(base.bottom()));
    (left < right && top < bottom).then(|| {
        let crop = Area { x: left - popup.x, y: top - popup.y, width: right - left, height: bottom - top };
        ((left - base.x, top - base.y), crop)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, width: i32, height: i32) -> Area {
        Area { x, y, width, height }
    }

    #[test]
    fn imagem_do_mesmo_tamanho_fica_um_para_um() {
        assert_eq!(fit((1600, 1000), (1600, 1000)), area(0, 0, 1600, 1000));
        assert_eq!(to_image((37, 999), (1600, 1000), (1600, 1000)), (37, 999));
    }

    #[test]
    fn imagem_maior_encolhe_e_o_clique_acompanha() {
        assert_eq!(fit((800, 800), (1600, 1000)), area(0, 150, 800, 500));
        assert_eq!(to_image((400, 400), (800, 800), (1600, 1000)), (800, 500));
        assert_eq!(to_image((400, 10), (800, 800), (1600, 1000)), (800, 0), "faixa de cima prende na borda");
        assert_eq!(to_image((9999, 9999), (800, 800), (1600, 1000)), (1599, 999));
    }

    #[test]
    fn imagem_menor_fica_centralizada_sem_ampliar() {
        assert_eq!(fit((1000, 1000), (500, 400)), area(250, 300, 500, 400));
        assert_eq!(fit((0, 0), (500, 400)).width, 1, "espelho minimizado não divide por zero");
    }

    #[test]
    fn janela_volta_para_dentro_da_tela() {
        let work = area(-1920, 0, 1920, 1040);
        assert_eq!(inside(area(-200, 900, 800, 600), work), area(-800, 440, 800, 600));
        assert_eq!(inside(area(0, 0, 5000, 5000), work), work);
    }

    #[test]
    fn popup_e_recortado_no_que_cobre_a_janela() {
        let base = area(100, 100, 400, 300);
        assert_eq!(overlay(area(150, 120, 50, 40), base), Some(((50, 20), area(0, 0, 50, 40))));
        assert_eq!(overlay(area(80, 380, 60, 60), base), Some(((0, 280), area(20, 0, 40, 20))));
        assert_eq!(overlay(area(600, 100, 10, 10), base), None);
    }
}
