//! Cursor virtual do servidor: decide entrada, movimento, troca e volta entre máquinas.
use crate::{Direction, Monitor, Point, ScreenLayout, Transition, edge_router};

/// Maior deslocamento crível num único evento de mouse (px). Acima disso é artefato
/// (evento calculado antes do cursor ser estacionado) e seria um salto falso no remoto.
pub const MAX_EVENT_DELTA: i32 = 1000;

pub fn plausible_delta(dx: i32, dy: i32) -> bool {
    dx.abs() <= MAX_EVENT_DELTA && dy.abs() <= MAX_EVENT_DELTA
}

#[derive(Debug, Clone, PartialEq)]
pub enum Focus {
    Home,
    Remote { machine: String, monitor_id: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    None,
    /// Começar a suprimir a entrada local e estacionar o cursor.
    Enter {
        machine: String,
        monitor_id: String,
        local_x: i32,
        local_y: i32,
    },
    Move {
        machine: String,
        monitor_id: String,
        local_x: i32,
        local_y: i32,
    },
    /// Remoto → outro remoto.
    Switch {
        from: String,
        to: String,
        monitor_id: String,
        local_x: i32,
        local_y: i32,
    },
    /// Parar de suprimir e posicionar o cursor local.
    ReturnHome {
        global_x: i32,
        global_y: i32,
    },
}

pub struct Router {
    /// Só telas conectadas: destino normal das bordas.
    layout: ScreenLayout,
    /// Layout completo, com telas ausentes: ponte até a próxima máquina conectada quando a do meio desliga.
    full: ScreenLayout,
    home: String,
    focus: Focus,
    /// Posição global do cursor virtual enquanto o foco é remoto.
    pos: Point,
    /// Cursor preso na tela atual (jogos, apps em tela cheia): bordas não trocam de máquina.
    locked: bool,
    /// Botão do mouse pressionado (arrastando): também não troca de máquina até soltar. Arrastar entre
    /// computadores não existe, e sair no meio do arrasto deixava o botão "preso" no servidor.
    held: bool,
}

impl Router {
    pub fn new(layout: ScreenLayout, home_machine: &str) -> Self {
        Self {
            full: layout.clone(),
            layout,
            home: home_machine.into(),
            focus: Focus::Home,
            pos: Point { x: 0.0, y: 0.0 },
            locked: false,
            held: false,
        }
    }

    pub fn set_layout(&mut self, connected: ScreenLayout, full: ScreenLayout) {
        self.layout = connected;
        self.full = full;
    }

    pub fn focus(&self) -> &Focus {
        &self.focus
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    pub fn set_held(&mut self, held: bool) {
        self.held = held;
    }

    /// As bordas não trocam de máquina: cursor preso pelo usuário ou botão pressionado.
    fn pinned(&self) -> bool {
        self.locked || self.held
    }

    /// Leva o cursor ao centro do primeiro monitor de `machine` (atalho de teclado).
    pub fn jump_to(&mut self, machine: &str) -> Action {
        if machine == self.home {
            return self.force_home();
        }
        let Some(target) = self.layout.monitores.iter().find(|m| m.machine == machine).cloned() else {
            return Action::None;
        };
        let b = target.bounds();
        let center = Point { x: (b.left + b.right) / 2.0, y: (b.top + b.bottom) / 2.0 };
        let previous = std::mem::replace(
            &mut self.focus,
            Focus::Remote { machine: machine.into(), monitor_id: target.id.clone() },
        );
        let Action::Move { local_x, local_y, .. } = self.move_within(&target, center) else { return Action::None };
        let monitor_id = target.id;
        match previous {
            Focus::Home => Action::Enter { machine: machine.into(), monitor_id, local_x, local_y },
            Focus::Remote { machine: from, .. } if from == machine => {
                Action::Move { machine: from, monitor_id, local_x, local_y }
            }
            Focus::Remote { machine: from, .. } => {
                Action::Switch { from, to: machine.into(), monitor_id, local_x, local_y }
            }
        }
    }

    /// Cursor local em casa: só a borda de um monitor da casa pode iniciar transição.
    pub fn on_home_cursor(&mut self, global_x: i32, global_y: i32) -> Action {
        if self.focus != Focus::Home || self.pinned() {
            return Action::None;
        }
        let (raw_x, raw_y) = (global_x as f64, global_y as f64);
        // Monitor da casa que contém o ponto; se o ponto veio além da tela (movimento rápido), o mais próximo.
        let homes = self.layout.monitores.iter().filter(|m| m.machine == self.home);
        let Some(source) = homes.min_by(|a, b| distance(a, raw_x, raw_y).total_cmp(&distance(b, raw_x, raw_y))) else {
            return Action::None;
        };
        let b = source.bounds();
        let (x, y) = (raw_x.clamp(b.left, b.right - 1.0), raw_y.clamp(b.top, b.bottom - 1.0));
        let candidates = [
            (raw_x >= b.right - 1.0, Direction::Right, Point { x: b.right, y }),
            (raw_x <= b.left, Direction::Left, Point { x: b.left, y }),
            (raw_y >= b.bottom - 1.0, Direction::Down, Point { x, y: b.bottom }),
            (raw_y <= b.top, Direction::Up, Point { x, y: b.top }),
        ];
        for (at_edge, direction, point) in candidates {
            if !at_edge {
                continue;
            }
            let Some((t, _)) = self.route(point, direction, &self.home) else { continue };
            if t.machine == self.home {
                continue;
            }
            self.pos = t.global;
            self.focus = Focus::Remote { machine: t.machine.clone(), monitor_id: t.monitor_id.clone() };
            let (local_x, local_y) = floor(t.local);
            return Action::Enter { machine: t.machine, monitor_id: t.monitor_id, local_x, local_y };
        }
        Action::None
    }

    /// Delta do mouse físico (pixels do servidor) aplicado em pixels lógicos do monitor-alvo.
    pub fn on_delta(&mut self, dx: i32, dy: i32) -> Action {
        let Focus::Remote { machine, monitor_id } = self.focus.clone() else { return Action::None };
        let Some(current) = self.layout.monitores.iter().find(|m| m.id == monitor_id).cloned() else {
            return self.go_home();
        };
        let next =
            Point { x: self.pos.x + dx as f64 * current.scale_fator, y: self.pos.y + dy as f64 * current.scale_fator };
        let b = current.bounds();
        if contains(&current, next.x, next.y) {
            return self.move_within(&current, next);
        }
        let clamped =
            Point { x: next.x.clamp(b.left, b.right - f64::EPSILON), y: next.y.clamp(b.top, b.bottom - f64::EPSILON) };
        // Eixo com maior ultrapassagem decide a borda; o outro fica preso dentro do monitor.
        let over_x = (next.x - clamped.x).abs();
        let over_y = (next.y - clamped.y).abs();
        let (direction, point) = if over_x >= over_y {
            if next.x >= b.right {
                (Direction::Right, Point { x: b.right, y: clamped.y })
            } else {
                (Direction::Left, Point { x: b.left, y: clamped.y })
            }
        } else if next.y >= b.bottom {
            (Direction::Down, Point { x: clamped.x, y: b.bottom })
        } else {
            (Direction::Up, Point { x: clamped.x, y: b.top })
        };
        match self.route(point, direction, &machine) {
            // Preso: só passa para outro monitor da mesma máquina.
            Some((t, bridged)) if t.machine == self.home && !self.pinned() => {
                self.focus = Focus::Home;
                // Um pixel para dentro: o pixel da borda é o gatilho de entrada e faria o cursor quicar de volta.
                let inward = match direction {
                    Direction::Left => Point { x: t.global.x - 1.0, ..t.global },
                    Direction::Right => Point { x: t.global.x + 1.0, ..t.global },
                    Direction::Up => Point { y: t.global.y - 1.0, ..t.global },
                    Direction::Down => Point { y: t.global.y + 1.0, ..t.global },
                };
                let landing = !bridged
                    && self.layout.monitores.iter().any(|m| m.machine == self.home && contains(m, inward.x, inward.y));
                let (global_x, global_y) = floor(if landing { inward } else { t.global });
                Action::ReturnHome { global_x, global_y }
            }
            Some((t, _)) if !self.pinned() || t.machine == machine => {
                self.pos = t.global;
                self.focus = Focus::Remote { machine: t.machine.clone(), monitor_id: t.monitor_id.clone() };
                let (local_x, local_y) = floor(t.local);
                if t.machine == machine {
                    Action::Move { machine, monitor_id: t.monitor_id, local_x, local_y }
                } else {
                    Action::Switch { from: machine, to: t.machine, monitor_id: t.monitor_id, local_x, local_y }
                }
            }
            _ => self.move_within(&current, next),
        }
    }

    /// Vizinho conectado da borda; sem ele, atravessa as telas ausentes (máquina desligada no meio do caminho)
    /// até a primeira tela conectada de outra máquina. `true` = veio pela ponte, já cai um pixel para dentro.
    fn route(&self, point: Point, direction: Direction, from: &str) -> Option<(Transition, bool)> {
        if let Ok(Some(t)) = edge_router(&self.layout, point, direction) {
            return Some((t, false));
        }
        let first = edge_router(&self.full, point, direction).ok()??;
        let online = |id: &str| self.layout.monitores.iter().find(|m| m.id == id);
        if online(&first.monitor_id).is_some() {
            return None;
        }
        // ponytail: busca em largura sobre poucas telas (O(n²)); chega a primeira encontrada, não a mais perto.
        let mut seen = vec![first.monitor_id.clone()];
        let mut queue = std::collections::VecDeque::from([first.monitor_id]);
        while let Some(id) = queue.pop_front() {
            let Some(absent) = self.full.monitores.iter().find(|m| m.id == id) else { continue };
            for next in &self.full.monitores {
                if next.machine == from || seen.contains(&next.id) {
                    continue;
                }
                let Some(global) = entry_point(absent, next, point) else { continue };
                if let Some(target) = online(&next.id) {
                    let t = Transition {
                        monitor_id: target.id.clone(),
                        machine: target.machine.clone(),
                        global,
                        local: target.global_to_local(global),
                    };
                    return Some((t, true));
                }
                seen.push(next.id.clone());
                queue.push_back(next.id.clone());
            }
        }
        None
    }

    pub fn on_disconnect(&mut self, machine: &str) -> Action {
        match &self.focus {
            Focus::Remote { machine: focused, .. } if focused == machine => self.go_home(),
            _ => Action::None,
        }
    }

    pub fn force_home(&mut self) -> Action {
        if self.focus == Focus::Home { Action::None } else { self.go_home() }
    }

    /// Clampa em pixels lógicos inteiros do monitor e emite Move.
    fn move_within(&mut self, monitor: &Monitor, global: Point) -> Action {
        let Focus::Remote { machine, monitor_id } = self.focus.clone() else { return Action::None };
        let max_x = (monitor.width as f64 / monitor.scale_fator).floor() - 1.0;
        let max_y = (monitor.height as f64 / monitor.scale_fator).floor() - 1.0;
        let local = monitor.global_to_local(global);
        let local = Point { x: local.x.clamp(0.0, max_x.max(0.0)), y: local.y.clamp(0.0, max_y.max(0.0)) };
        self.pos = monitor.local_to_global(local);
        let (local_x, local_y) = floor(local);
        Action::Move { machine, monitor_id, local_x, local_y }
    }

    /// Volta ao centro do primeiro monitor da casa.
    fn go_home(&mut self) -> Action {
        self.focus = Focus::Home;
        let center = self
            .layout
            .monitores
            .iter()
            .find(|m| m.machine == self.home)
            .map(|m| {
                let b = m.bounds();
                Point { x: (b.left + b.right) / 2.0, y: (b.top + b.bottom) / 2.0 }
            })
            .unwrap_or(Point { x: 0.0, y: 0.0 });
        let (global_x, global_y) = floor(center);
        Action::ReturnHome { global_x, global_y }
    }
}

/// Máquinas da esquerda para a direita na mesa (numeração dos atalhos e do menu). Usar o layout completo,
/// não só o das conectadas: o número de cada máquina não muda quando outra desconecta.
pub fn machines_in_order(layout: &ScreenLayout) -> Vec<String> {
    let mut firsts: Vec<(i32, i32, &str)> = Vec::new();
    for m in &layout.monitores {
        match firsts.iter_mut().find(|(_, _, name)| *name == m.machine) {
            Some(entry) => {
                if (m.x, m.y) < (entry.0, entry.1) {
                    (entry.0, entry.1) = (m.x, m.y)
                }
            }
            None => firsts.push((m.x, m.y, &m.machine)),
        }
    }
    firsts.sort();
    firsts.into_iter().map(|(_, _, name)| name.to_string()).collect()
}

/// Máquina aceita por `accepts` mais próxima de `from` naquele lado da mesa: alguma tela dela fica à frente de uma
/// tela de `from`, na mesma faixa. As que não aceitam são puladas (o Mac no meio do caminho, por exemplo).
pub fn machine_toward(
    layout: &ScreenLayout,
    from: &str,
    direction: Direction,
    accepts: impl Fn(&str) -> bool,
) -> Option<String> {
    let mut best: Option<(f64, &str)> = None;
    for source in layout.monitores.iter().filter(|m| m.machine == from) {
        for target in layout.monitores.iter().filter(|m| m.machine != from && accepts(&m.machine)) {
            let (a, b) = (source.bounds(), target.bounds());
            let distance = match direction {
                Direction::Left => a.left - b.right,
                Direction::Right => b.left - a.right,
                Direction::Up => a.top - b.bottom,
                Direction::Down => b.top - a.bottom,
            };
            let aligned = match direction {
                Direction::Left | Direction::Right => a.top < b.bottom && b.top < a.bottom,
                Direction::Up | Direction::Down => a.left < b.right && b.left < a.right,
            };
            if aligned && distance >= 0.0 && best.is_none_or(|(nearest, _)| distance < nearest) {
                best = Some((distance, &target.machine));
            }
        }
    }
    best.map(|(_, machine)| machine.to_string())
}

fn contains(m: &Monitor, x: f64, y: f64) -> bool {
    let b = m.bounds();
    x >= b.left && x < b.right && y >= b.top && y < b.bottom
}

/// Distância do ponto aos bounds do monitor (0 dentro).
fn distance(m: &Monitor, x: f64, y: f64) -> f64 {
    let b = m.bounds();
    let dx = (b.left - x).max(0.0).max(x - (b.right - 1.0));
    let dy = (b.top - y).max(0.0).max(y - (b.bottom - 1.0));
    dx.hypot(dy)
}

/// Ponto em `to` junto da borda que encosta em `from`, um pixel além do pixel de borda (que é gatilho de saída
/// e faria o cursor quicar). `None` se só se tocam no canto ou nem se tocam.
fn entry_point(from: &Monitor, to: &Monitor, near: Point) -> Option<Point> {
    let (a, b) = (from.bounds(), to.bounds());
    let (top, bottom) = (a.top.max(b.top), a.bottom.min(b.bottom));
    let (left, right) = (a.left.max(b.left), a.right.min(b.right));
    let x = if a.right == b.left && top < bottom {
        b.left + 1.0
    } else if a.left == b.right && top < bottom {
        b.right - 2.0
    } else {
        let y = if a.bottom == b.top && left < right {
            b.top + 1.0
        } else if a.top == b.bottom && left < right {
            b.bottom - 2.0
        } else {
            return None;
        };
        return Some(Point { x: near.x.clamp(left, right - 1.0), y });
    };
    Some(Point { x, y: near.y.clamp(top, bottom - 1.0) })
}

fn floor(p: Point) -> (i32, i32) {
    (p.x.floor() as i32, p.y.floor() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Monitor;

    fn monitor(id: &str, machine: &str, x: i32, width: i32, height: i32, scale: f64) -> Monitor {
        Monitor { id: id.into(), machine: machine.into(), x, y: 0, width, height, scale_fator: scale }
    }

    fn router() -> Router {
        let layout = ScreenLayout {
            monitores: vec![
                monitor("h", "home", 0, 1920, 1080, 1.0),
                monitor("w", "win2", 1920, 1920, 1080, 1.5),
                monitor("m", "mac", -1440, 1440, 900, 2.0),
            ],
        };
        Router::new(layout, "home")
    }

    fn entered_win2() -> Router {
        let mut r = router();
        assert!(matches!(r.on_home_cursor(1919, 500), Action::Enter { .. }));
        r
    }

    #[test]
    fn maquinas_numeradas_da_esquerda_para_a_direita() {
        assert_eq!(machines_in_order(&router().layout), ["mac", "home", "win2"]);
    }

    #[test]
    fn seta_acha_a_maquina_daquele_lado_que_aceita_janelas() {
        let at =
            |id: &str, machine: &str, x, y, width, height| Monitor { y, ..monitor(id, machine, x, width, height, 1.0) };
        // Mesa real: win2 à esquerda, com o Mac no meio do caminho e também acima da casa.
        let layout = ScreenLayout {
            monitores: vec![
                at("h1", "home", 0, 0, 3440, 1440),
                at("h2", "home", 3440, 0, 2560, 1600),
                at("w", "win2", -3390, -635, 1920, 1200),
                at("m1", "mac", -1470, -635, 1470, 956),
                at("m3", "mac", 0, -1440, 3440, 1440),
            ],
        };
        let toward = |from, direction, accepted: &[&str]| {
            machine_toward(&layout, from, direction, |machine| accepted.contains(&machine))
        };
        use Direction::*;
        assert_eq!(toward("home", Left, &["win2"]).as_deref(), Some("win2"), "pula o Mac, que não aceita");
        assert_eq!(toward("home", Left, &["win2", "mac"]).as_deref(), Some("mac"), "a mais próxima ganha");
        assert_eq!(toward("home", Up, &["win2", "mac"]).as_deref(), Some("mac"));
        assert_eq!(toward("home", Up, &["win2"]), None, "win2 não fica acima");
        assert_eq!(toward("home", Right, &["win2", "mac"]), None);
        assert_eq!(toward("home", Down, &["win2", "mac"]), None);
        assert_eq!(toward("win2", Right, &["home"]).as_deref(), Some("home"), "a volta");
        assert_eq!(toward("win2", Left, &["home"]), None);
    }

    #[test]
    fn atalho_pula_para_o_centro_da_maquina() {
        let mut r = router();
        assert_eq!(
            r.jump_to("win2"),
            Action::Enter { machine: "win2".into(), monitor_id: "w".into(), local_x: 640, local_y: 360 }
        );
        assert_eq!(
            r.jump_to("mac"),
            Action::Switch {
                from: "win2".into(),
                to: "mac".into(),
                monitor_id: "m".into(),
                local_x: 360,
                local_y: 225
            }
        );
        assert_eq!(
            r.jump_to("mac"),
            Action::Move { machine: "mac".into(), monitor_id: "m".into(), local_x: 360, local_y: 225 }
        );
        assert_eq!(r.jump_to("home"), Action::ReturnHome { global_x: 960, global_y: 540 });
        assert_eq!(r.jump_to("home"), Action::None, "já em casa");
        assert_eq!(r.jump_to("desconhecida"), Action::None);
    }

    #[test]
    fn cursor_preso_nao_atravessa_bordas() {
        let mut r = router();
        r.set_locked(true);
        assert_eq!(r.on_home_cursor(1919, 500), Action::None);
        let mut r = entered_win2();
        r.set_locked(true);
        assert!(matches!(r.on_delta(-900, 0), Action::Move { ref machine, .. } if machine == "win2"));
        r.set_locked(false);
        assert!(matches!(r.on_delta(-900, 0), Action::ReturnHome { .. }));
    }

    #[test]
    fn arrastando_nao_sai_do_computador_ate_soltar_o_botao() {
        let mut r = entered_win2();
        r.set_held(true);
        assert!(
            matches!(r.on_delta(-900, 0), Action::Move { ref machine, .. } if machine == "win2"),
            "o botão segue pressionado: fica no remoto"
        );
        r.set_held(false);
        assert!(matches!(r.on_delta(-900, 0), Action::ReturnHome { .. }));
        r.set_held(true);
        assert_eq!(r.on_home_cursor(1919, 500), Action::None, "nem entra arrastando");
    }

    #[test]
    fn cursor_preso_ainda_passa_entre_monitores_da_mesma_maquina() {
        let layout = ScreenLayout {
            monitores: vec![
                monitor("h", "home", 0, 1920, 1080, 1.0),
                monitor("w1", "win2", 1920, 1920, 1080, 1.0),
                monitor("w2", "win2", 3840, 1920, 1080, 1.0),
            ],
        };
        let mut r = Router::new(layout, "home");
        assert!(matches!(r.on_home_cursor(1919, 500), Action::Enter { .. }));
        r.set_locked(true);
        assert!(matches!(r.on_delta(2000, 0), Action::Move { ref monitor_id, .. } if monitor_id == "w2"));
        assert!(
            matches!(r.on_delta(2500, 0), Action::Move { ref monitor_id, .. } if monitor_id == "w2"),
            "sem vizinho: fica"
        );
    }

    #[test]
    fn borda_direita_entra_no_win2() {
        let mut r = router();
        assert_eq!(
            r.on_home_cursor(1919, 500),
            Action::Enter { machine: "win2".into(), monitor_id: "w".into(), local_x: 0, local_y: 333 }
        );
        assert_eq!(r.focus(), &Focus::Remote { machine: "win2".into(), monitor_id: "w".into() });
    }

    #[test]
    fn meio_da_tela_nao_faz_nada() {
        assert_eq!(router().on_home_cursor(900, 500), Action::None);
    }

    #[test]
    fn delta_move_no_remoto() {
        let mut r = entered_win2();
        assert_eq!(
            r.on_delta(10, -3),
            Action::Move { machine: "win2".into(), monitor_id: "w".into(), local_x: 10, local_y: 330 }
        );
    }

    #[test]
    fn delta_volta_para_casa_pela_esquerda() {
        let mut r = entered_win2();
        r.on_delta(5, 0);
        assert_eq!(r.on_delta(-6, 0), Action::ReturnHome { global_x: 1918, global_y: 500 });
        assert_eq!(r.focus(), &Focus::Home);
    }

    #[test]
    fn delta_grande_atravessa_borda() {
        let mut r = entered_win2();
        assert!(matches!(r.on_delta(-5000, 0), Action::ReturnHome { global_x: 1918, .. }));
    }

    #[test]
    fn escala_mista_e_coordenada_negativa() {
        let mut r = router();
        match r.on_home_cursor(0, 899) {
            Action::Enter { machine, local_x, local_y, .. } => {
                assert_eq!(machine, "mac");
                assert!((0..720).contains(&local_x), "x={local_x}");
                assert!((0..450).contains(&local_y), "y={local_y}");
            }
            other => panic!("esperava Enter, veio {other:?}"),
        }
        match r.on_delta(-100, 0) {
            Action::Move { local_x, .. } => assert!((0..720).contains(&local_x)),
            other => panic!("esperava Move, veio {other:?}"),
        }
    }

    #[test]
    fn sem_vizinho_clampa() {
        let mut r = entered_win2();
        assert!(matches!(r.on_delta(10_000, 0), Action::Move { local_x: 1279, .. }));
        assert!(matches!(r.on_delta(0, 10_000), Action::Move { local_y: 719, .. }));
    }

    #[test]
    fn queda_com_cursor_remoto_volta_para_casa() {
        let mut r = entered_win2();
        assert_eq!(r.on_disconnect("mac"), Action::None);
        assert!(matches!(r.on_disconnect("win2"), Action::ReturnHome { .. }));
        assert_eq!(r.focus(), &Focus::Home);
        assert_eq!(r.on_disconnect("win2"), Action::None);
    }

    #[test]
    fn hotkey_de_emergencia() {
        let mut r = entered_win2();
        assert!(matches!(r.force_home(), Action::ReturnHome { .. }));
        assert_eq!(r.force_home(), Action::None);
    }

    #[test]
    fn maquina_desligada_no_meio_vira_ponte_ate_a_proxima() {
        // win2 ← mac (2 telas) ← casa embaixo da tela grande do mac; o mac desliga.
        let at = |id: &str, machine: &str, x, y, width, height| Monitor {
            id: id.into(),
            machine: machine.into(),
            x,
            y,
            width,
            height,
            scale_fator: 1.0,
        };
        let full = ScreenLayout {
            monitores: vec![
                at("w", "win2", 0, 100, 1920, 1200),
                at("m1", "mac", 1920, 100, 1470, 956),
                at("m2", "mac", 3390, 0, 3440, 1440),
                at("h", "home", 3390, 1440, 3440, 1440),
            ],
        };
        let connected =
            ScreenLayout { monitores: full.monitores.iter().filter(|m| m.machine != "mac").cloned().collect() };
        let mut r = Router::new(connected.clone(), "home");
        assert_eq!(r.on_home_cursor(4000, 1440), Action::None, "sem a ponte o win2 fica inalcançável");
        r.set_layout(connected, full);
        assert_eq!(
            r.on_home_cursor(4000, 1440),
            Action::Enter { machine: "win2".into(), monitor_id: "w".into(), local_x: 1918, local_y: 955 }
        );
        // Volta pelo mesmo caminho, caindo um pixel dentro da casa (sem quicar de volta).
        assert_eq!(r.on_delta(5, 0), Action::ReturnHome { global_x: 3390, global_y: 1441 });
    }

    #[test]
    fn layout_sem_o_monitor_focado_volta_para_casa() {
        let mut r = entered_win2();
        let home = ScreenLayout { monitores: vec![monitor("h", "home", 0, 1920, 1080, 1.0)] };
        r.set_layout(home.clone(), home);
        assert!(matches!(r.on_delta(1, 0), Action::ReturnHome { .. }));
    }

    #[test]
    fn remoto_para_remoto_troca() {
        let layout = ScreenLayout {
            monitores: vec![
                monitor("h", "home", 0, 1920, 1080, 1.0),
                monitor("w", "win2", 1920, 1920, 1080, 1.0),
                monitor("m", "mac", 3840, 1920, 1080, 1.0),
            ],
        };
        let mut r = Router::new(layout, "home");
        r.on_home_cursor(1919, 10);
        assert_eq!(
            r.on_delta(1920, 0),
            Action::Switch { from: "win2".into(), to: "mac".into(), monitor_id: "m".into(), local_x: 0, local_y: 10 }
        );
    }

    #[test]
    fn volta_nao_quica_para_o_remoto() {
        let mut r = entered_win2();
        let Action::ReturnHome { global_x, global_y } = r.on_delta(-10, 0) else { panic!("esperava ReturnHome") };
        // Movimento só vertical logo após voltar não pode reentrar no remoto.
        assert_eq!(r.on_home_cursor(global_x, global_y + 1), Action::None);
    }

    #[test]
    fn ponto_alem_da_borda_da_casa_tambem_dispara() {
        let mut r = router();
        assert!(matches!(r.on_home_cursor(2500, 500), Action::Enter { ref machine, .. } if machine == "win2"));
    }

    #[test]
    fn salto_impossivel_e_descartado() {
        assert!(plausible_delta(30, -12));
        assert!(plausible_delta(-MAX_EVENT_DELTA, MAX_EVENT_DELTA));
        assert!(!plausible_delta(4279, 0), "corrida do park: borda menos centro");
        assert!(!plausible_delta(0, -MAX_EVENT_DELTA - 1));
    }
}
