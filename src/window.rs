//! Protocolo de levar uma janela a outro computador: quem tem a janela (origem) manda o vídeo dela e quem a mostra
//! (destino) devolve confirmações e entrada. Um stream por janela; os agentes só repassam os bytes entre a rede e
//! o `mousex-window`, que lê e escreve por aqui (por isso a leitura é síncrona).
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

/// Primeiros bytes do stream: distingue de outro uso futuro de stream bidirecional e fixa a versão do formato.
pub const PREAMBLE: [u8; 2] = [0x57, 1];
/// Quadros enviados e ainda não confirmados: mais que isso só vira atraso e disputa a rede com o mouse.
pub const MAX_IN_FLIGHT: u32 = 2;
/// Maior lado de uma janela aceito dos dois lados (limite do H.264 de hardware).
pub const MAX_SIDE: u32 = 4096;
const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_VIDEO_BYTES: usize = 16 * 1024 * 1024;
const KIND_MESSAGE: u8 = 1;
const KIND_VIDEO: u8 = 2;
/// seq + largura + altura.
const VIDEO_HEADER: usize = 12;

/// Origem → destino.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum FromSource {
    /// Primeira mensagem do stream.
    Open {
        title: String,
        machine: String,
        width: u32,
        height: u32,
    },
    Title(String),
    /// A janela real fechou.
    Closed,
    /// A janela voltou a ser usada na origem.
    Returned,
}

/// Destino → origem. Coordenadas em pixels da imagem recebida.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum FromMirror {
    /// Quadro `seq` já exibido.
    Ack(u32),
    /// O espelho ganhou ou perdeu o foco: só com foco a origem aceita entrada.
    Focus(bool),
    Pointer {
        x: i32,
        y: i32,
    },
    Button {
        button: u8,
        down: bool,
        x: i32,
        y: i32,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },
    Key {
        hid: u16,
        down: bool,
    },
    Resize {
        width: u32,
        height: u32,
    },
    /// Botão "Devolver".
    Return,
    /// X do espelho: pedir à janela real que feche (ela pode perguntar antes, ou recusar).
    Close,
}

/// Um quadro H.264 (Annex B), do tamanho exato da janela.
#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub seq: u32,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Frame<M> {
    Message(M),
    Video(Video),
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

fn valid_size(width: u32, height: u32) -> bool {
    (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height)
}

fn write_frame(writer: &mut impl Write, kind: u8, parts: &[&[u8]]) -> io::Result<()> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    let mut frame = Vec::with_capacity(5 + length);
    frame.push(kind);
    frame.extend((length as u32).to_le_bytes());
    parts.iter().for_each(|part| frame.extend(*part));
    writer.write_all(&frame)?;
    writer.flush()
}

pub fn write_message(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_MESSAGE_BYTES {
        return Err(invalid("window message above the size limit"));
    }
    write_frame(writer, KIND_MESSAGE, &[&body])
}

pub fn write_video(writer: &mut impl Write, video: &Video) -> io::Result<()> {
    if video.data.len() > MAX_VIDEO_BYTES || !valid_size(video.width, video.height) {
        return Err(invalid("video frame above the size limit"));
    }
    let mut header = [0u8; VIDEO_HEADER];
    header[..4].copy_from_slice(&video.seq.to_le_bytes());
    header[4..8].copy_from_slice(&video.width.to_le_bytes());
    header[8..].copy_from_slice(&video.height.to_le_bytes());
    write_frame(writer, KIND_VIDEO, &[&header, &video.data])
}

/// Próximo quadro; mensagem que esta versão não conhece é pulada (par mais novo durante uma atualização).
pub fn read_frame<M: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Frame<M>> {
    loop {
        let mut head = [0u8; 5];
        reader.read_exact(&mut head)?;
        let length = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        // O limite vem antes de reservar memória: o tamanho é o que o outro lado disse.
        let limit = match head[0] {
            KIND_MESSAGE => MAX_MESSAGE_BYTES,
            KIND_VIDEO => MAX_VIDEO_BYTES + VIDEO_HEADER,
            _ => return Err(invalid("unknown window frame")),
        };
        if length > limit {
            return Err(invalid("window frame above the size limit"));
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body)?;
        if head[0] == KIND_MESSAGE {
            match serde_json::from_slice(&body) {
                Ok(message) => return Ok(Frame::Message(message)),
                Err(_) => continue,
            }
        }
        if length <= VIDEO_HEADER {
            return Err(invalid("empty video frame"));
        }
        let data = body.split_off(VIDEO_HEADER);
        let word = |at: usize| u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
        let video = Video { seq: word(0), width: word(4), height: word(8), data };
        if !valid_size(video.width, video.height) {
            return Err(invalid("invalid video size"));
        }
        return Ok(Frame::Video(video));
    }
}

/// Controle de envio: no máximo `MAX_IN_FLIGHT` quadros sem confirmação. O que passa disso não é codificado; fica só
/// a lembrança de que há imagem nova, enviada na próxima confirmação (a última imagem sempre chega).
#[derive(Debug, Default)]
pub struct Pacer {
    sent: u32,
    acked: u32,
    waiting: bool,
}

impl Pacer {
    /// Há imagem nova: `true` se pode codificar e enviar agora.
    pub fn image(&mut self) -> bool {
        self.waiting = self.in_flight() >= MAX_IN_FLIGHT;
        !self.waiting
    }

    /// Número do quadro que vai ser enviado.
    pub fn next_seq(&mut self) -> u32 {
        self.sent = self.sent.wrapping_add(1);
        self.sent
    }

    /// Confirmação do destino: `true` se havia imagem esperando a vez. Número fora da janela é ignorado.
    pub fn ack(&mut self, seq: u32) -> bool {
        if self.sent.wrapping_sub(seq) >= self.in_flight() {
            return false;
        }
        self.acked = seq;
        std::mem::take(&mut self.waiting)
    }

    pub fn in_flight(&self) -> u32 {
        self.sent.wrapping_sub(self.acked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video() -> Video {
        Video { seq: 7, width: 1600, height: 1000, data: vec![0, 0, 0, 1, 0x65] }
    }

    #[test]
    fn mensagens_e_video_vao_e_voltam_na_ordem() {
        let open =
            FromSource::Open { title: "Orca — ção".into(), machine: "win2".into(), width: 1600, height: 1000 };
        let mut wire = Vec::new();
        write_message(&mut wire, &open).expect("open");
        write_video(&mut wire, &video()).expect("vídeo");
        write_message(&mut wire, &FromSource::Closed).expect("closed");
        let mut reader = wire.as_slice();
        assert_eq!(read_frame(&mut reader).expect("1"), Frame::Message(open));
        assert_eq!(read_frame::<FromSource>(&mut reader).expect("2"), Frame::Video(video()));
        assert_eq!(read_frame(&mut reader).expect("3"), Frame::Message(FromSource::Closed));
        assert!(read_frame::<FromSource>(&mut reader).is_err(), "fim do stream");
    }

    #[test]
    fn mensagem_desconhecida_e_pulada() {
        let mut wire = Vec::new();
        write_message(&mut wire, &serde_json::json!({ "DoFuturo": 1 })).expect("nova");
        write_message(&mut wire, &FromMirror::Return).expect("return");
        assert_eq!(read_frame(&mut wire.as_slice()).expect("leitura"), Frame::Message(FromMirror::Return));
    }

    #[test]
    fn tamanhos_absurdos_sao_recusados_sem_reservar_memoria() {
        for kind in [KIND_MESSAGE, KIND_VIDEO, 9] {
            let mut wire = vec![kind];
            wire.extend(u32::MAX.to_le_bytes());
            let error = read_frame::<FromSource>(&mut wire.as_slice()).expect_err("recusado");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        let huge = Video { width: MAX_SIDE + 1, ..video() };
        assert!(write_video(&mut Vec::new(), &huge).is_err());
        let mut wire = Vec::new();
        write_video(&mut wire, &video()).expect("vídeo");
        wire[9..13].copy_from_slice(&0u32.to_le_bytes());
        assert!(read_frame::<FromSource>(&mut wire.as_slice()).is_err(), "largura zero");
    }

    #[test]
    fn nunca_ha_mais_de_dois_quadros_sem_confirmacao_e_a_ultima_imagem_sai() {
        let mut pacer = Pacer::default();
        assert!(pacer.image());
        let first = pacer.next_seq();
        assert!(pacer.image());
        let second = pacer.next_seq();
        assert!(!pacer.image(), "o terceiro espera");
        assert!(!pacer.image());
        assert_eq!(pacer.in_flight(), MAX_IN_FLIGHT);
        assert!(pacer.ack(first), "há imagem esperando");
        pacer.next_seq();
        assert!(!pacer.ack(second), "nada novo desde então");
    }

    #[test]
    fn confirmacao_repetida_ou_inventada_nao_abre_a_janela_de_envio() {
        let mut pacer = Pacer::default();
        let first = pacer.next_seq();
        pacer.next_seq();
        pacer.ack(first);
        for bogus in [first, 0, 99, u32::MAX] {
            pacer.ack(bogus);
            assert_eq!(pacer.in_flight(), 1, "{bogus}");
        }
    }
}
