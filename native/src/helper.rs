//! Inicia um programa auxiliar sem os direitos de administrador do agente, falando com ele por stdin/stdout.
//! O espelho decodifica vídeo que vem de outra máquina: uma falha ali não pode valer administrador aqui.
use crate::access::{current_user_sid, process_token, Handle};
use std::{
    io::{self, PipeReader, PipeWriter},
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
    ptr,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        CreateRestrictedToken, CreateWellKnownSid, GetLengthSid, GetSecurityDescriptorDacl, SetTokenInformation,
        TokenDefaultDacl, TokenIntegrityLevel, WinBuiltinAdministratorsSid, WinMediumLabelSid, ACL,
        DISABLE_MAX_PRIVILEGE, PSECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT,
        TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        WELL_KNOWN_SID_TYPE,
    },
    System::Threading::{
        CreateProcessAsUserW, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOW,
    },
};

/// Marca de rótulo de integridade em `SID_AND_ATTRIBUTES`.
const SE_GROUP_INTEGRITY: u32 = 0x20;

pub struct StandardChild {
    process: Handle,
    pub stdin: Option<PipeWriter>,
    pub stdout: Option<PipeReader>,
    pub stderr: Option<PipeReader>,
}

// SAFETY: handles de processo e de pipe podem ser usados de qualquer thread.
unsafe impl Send for StandardChild {}

impl StandardChild {
    /// `true` se o programa terminou dentro do prazo.
    pub fn wait(&self, limit: Duration) -> bool {
        // SAFETY: handle vivo enquanto `self` existir.
        unsafe { WaitForSingleObject(self.process.0, limit.as_millis() as u32) == WAIT_OBJECT_0 }
    }

    pub fn kill(&self) {
        // SAFETY: handle criado por nós, com todos os direitos.
        unsafe { TerminateProcess(self.process.0, 1) };
    }
}

type Sid = [u8; SECURITY_MAX_SID_SIZE as usize];

fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Sid> {
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = sid.len() as u32;
    // SAFETY: buffer do tamanho máximo de um SID.
    if unsafe { CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr() as _, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Token do usuário comum: Administradores só para negar, sem privilégios e integridade média.
fn standard_token() -> io::Result<Handle> {
    let own = process_token(TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT)?;
    let mut admins = well_known(WinBuiltinAdministratorsSid)?;
    let mut medium = well_known(WinMediumLabelSid)?;
    let user = current_user_sid()?;
    // Objetos que o programa criar: dele e do SYSTEM. O padrão do agente elevado só daria acesso a Administradores.
    let sddl: Vec<u16> = format!("D:(A;;GA;;;SY)(A;;GA;;;{user})").encode_utf16().chain(Some(0)).collect();
    // SAFETY: SIDs e ponteiros vivos até o fim; descritor do sistema liberado com LocalFree; token fechado por `Handle`.
    unsafe {
        let deny = SID_AND_ATTRIBUTES { Sid: admins.as_mut_ptr() as _, Attributes: 0 };
        let (none, mut token): (_, HANDLE) = (ptr::null(), ptr::null_mut());
        check(CreateRestrictedToken(own.0, DISABLE_MAX_PRIVILEGE, 1, &deny, 0, none, 0, ptr::null(), &mut token))?;
        let token = Handle(token);
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: medium.as_mut_ptr() as _, Attributes: SE_GROUP_INTEGRITY },
        };
        let size = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(medium.as_mut_ptr() as _);
        check(SetTokenInformation(token.0, TokenIntegrityLevel, &label as *const _ as _, size))?;
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        ))?;
        let (mut present, mut defaulted, mut acl): (_, _, *mut ACL) = (0, 0, ptr::null_mut());
        let dacl =
            check(GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)).and_then(|()| {
                let default = TOKEN_DEFAULT_DACL { DefaultDacl: acl };
                let size = size_of::<TOKEN_DEFAULT_DACL>() as u32;
                check(SetTokenInformation(token.0, TokenDefaultDacl, &default as *const _ as _, size))
            });
        LocalFree(descriptor as _);
        dacl?;
        Ok(token)
    }
}

/// Inicia `exe` (sem aspas nos argumentos: só palavras fixas do agente) como usuário comum, sem janela de console.
pub fn spawn_standard(exe: &Path, arguments: &str) -> io::Result<StandardChild> {
    let token = standard_token()?;
    let ((child_in, stdin), (stdout, child_out), (stderr, child_err)) = (io::pipe()?, io::pipe()?, io::pipe()?);
    let inherited = [child_in.as_raw_handle(), child_out.as_raw_handle(), child_err.as_raw_handle()];
    for handle in inherited {
        // SAFETY: handle vivo; só as pontas do filho são herdáveis, e elas fecham no fim desta função.
        check(unsafe { SetHandleInformation(handle as _, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) })?;
    }
    let path: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut line: Vec<u16> = format!("\"{}\" {arguments}", exe.display()).encode_utf16().chain(Some(0)).collect();
    // SAFETY: estruturas zeradas e preenchidas aqui; textos vivos durante a chamada; handles devolvidos são fechados.
    unsafe {
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = inherited[0] as _;
        startup.hStdOutput = inherited[1] as _;
        startup.hStdError = inherited[2] as _;
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        check(CreateProcessAsUserW(
            token.0,
            path.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            CREATE_NO_WINDOW,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut process,
        ))?;
        drop(Handle(process.hThread));
        Ok(StandardChild {
            process: Handle(process.hProcess),
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr: Some(stderr),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn system(name: &str) -> std::path::PathBuf {
        std::path::Path::new(&std::env::var("SystemRoot").expect("SystemRoot")).join("System32").join(name)
    }

    fn output(mut child: StandardChild, input: &[u8]) -> String {
        child.stdin.take().expect("stdin").write_all(input).expect("entrada");
        let mut bytes = Vec::new();
        child.stdout.take().expect("stdout").read_to_end(&mut bytes).expect("saída");
        assert!(child.wait(Duration::from_secs(10)), "o programa não terminou");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Na CI o teste roda elevado, como o agente: é lá que ele prova a perda dos direitos.
    #[test]
    fn auxiliar_roda_com_integridade_media_e_sem_administrador() {
        let groups = output(spawn_standard(&system("whoami.exe"), "/groups /fo csv").expect("whoami"), b"");
        assert!(groups.contains("S-1-16-8192"), "integridade média: {groups}");
        assert!(!groups.contains("S-1-16-12288"), "sem integridade alta: {groups}");
        let privileges = output(spawn_standard(&system("whoami.exe"), "/priv /fo csv").expect("whoami"), b"");
        assert!(!privileges.contains("SeDebugPrivilege"), "{privileges}");
    }

    #[test]
    fn entrada_e_saida_passam_pelos_pipes_e_o_fim_da_entrada_chega() {
        let text =
            output(spawn_standard(&system("findstr.exe"), "janela").expect("findstr"), b"uma janela\r\noutra\r\n");
        assert_eq!(text.trim(), "uma janela");
    }
}
