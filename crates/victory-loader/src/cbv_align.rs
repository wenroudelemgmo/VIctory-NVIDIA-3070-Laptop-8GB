//! The title's constant buffers placed at 256 bytes (`VICTORY_CBV_ALIGN`,
//! off by default; only with `VICTORY_HEAP_TWIN=1`).

use windows_sys::Win32::System::{
    Diagnostics::Debug::FlushInstructionCache,
    Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect},
    Threading::GetCurrentProcess,
};

#[derive(Clone, Copy, Debug)]
pub struct Swap<'a> {
    pub name: &'a str,
    pub rva: usize,
    pub expect: &'a [u8],
    pub write: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct Detour<'a> {
    pub name: &'a str,
    pub rva: usize,
    pub expect: &'a [u8],
    pub body: &'a [u8],
}

#[derive(Clone, Debug, Default)]
pub struct Plan<'a> {
    pub pool: Vec<Swap<'a>>,
    pub view_block: Option<Swap<'a>>,
    pub heap_shifts: Vec<Swap<'a>>,
    pub heap_rounds: Vec<Detour<'a>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub pool: usize,
    pub view_block: bool,
    pub heap: bool,
}

fn fits(size: usize, rva: usize, len: usize) -> bool {
    rva.checked_add(len).is_some_and(|end| end <= size)
}

fn there(read: &dyn Fn(usize, usize) -> Option<Vec<u8>>, rva: usize, expect: &[u8]) -> bool {
    read(rva, expect.len()).is_some_and(|b| b == expect)
}

fn heap_there(read: &dyn Fn(usize, usize) -> Option<Vec<u8>>, plan: &Plan) -> bool {
    !plan.heap_shifts.is_empty()
        && plan.heap_shifts.iter().all(|s| s.expect.len() == s.write.len() && there(read, s.rva, s.expect))
        && plan.heap_rounds.iter().all(|d| d.expect.len() >= 5 && there(read, d.rva, d.expect))
}

fn stub_code(body: &[u8], stub: usize, back: usize) -> Option<Vec<u8>> {
    let mut code = body.to_vec();
    code.extend(crate::console_insn::jump(stub + body.len(), back)?);
    Some(code)
}

fn entry_code(at: usize, stub: usize, len: usize) -> Option<Vec<u8>> {
    let mut code = crate::console_insn::jump(at, stub)?.to_vec();
    if code.len() > len {
        return None;
    }
    code.resize(len, 0x90);
    Some(code)
}

unsafe fn put(at: usize, bytes: &[u8]) -> bool {
    let mut old = 0;
    // SAFETY: by the caller.
    unsafe {
        if VirtualProtect(at as *const _, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        let mut ignored = 0;
        VirtualProtect(at as *const _, bytes.len(), old, &mut ignored);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, bytes.len());
    }
    true
}

unsafe fn install_heap(base: usize, read: &dyn Fn(usize, usize) -> Option<Vec<u8>>, plan: &Plan) -> bool {
    if !heap_there(read, plan) {
        return false;
    }
    let Some(first) = plan.heap_rounds.first() else {
        return false;
    };
    let Some(stubs) = crate::console_insn::near(base + first.rva) else {
        return false;
    };
    let mut entries = Vec::new();
    for (k, d) in plan.heap_rounds.iter().enumerate() {
        let at = base + d.rva;
        let stub = stubs + k * 64;
        let (Some(code), Some(entry)) = (stub_code(d.body, stub, at + d.expect.len()), entry_code(at, stub, d.expect.len())) else {
            return false;
        };
        if code.len() > 64 {
            return false;
        }
        // SAFETY: the fresh memory `near` made for code, which nothing runs yet.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, code.len()) };
        entries.push((at, entry));
    }
    // SAFETY: the checked places, before any title code runs.
    unsafe {
        FlushInstructionCache(GetCurrentProcess(), stubs as *const _, 64 * plan.heap_rounds.len());
        for s in &plan.heap_shifts {
            put(base + s.rva, s.write);
        }
        for (at, entry) in entries {
            put(at, &entry);
        }
    }
    true
}

/// # Safety
/// The image stays mapped, it is the build `plan` was made for, and no thread runs its code yet.
pub unsafe fn install(base: usize, size: usize, level: u32, plan: &Plan) -> Installed {
    let mut done = Installed::default();
    if level == 0 {
        return done;
    }
    // SAFETY: inside the mapped image (checked by `fits`), by the caller.
    let read = |rva: usize, len: usize| fits(size, rva, len).then(|| unsafe { std::slice::from_raw_parts((base + rva) as *const u8, len) }.to_vec());
    if level >= 2 {
        // SAFETY: by the caller.
        done.heap = unsafe { install_heap(base, &read, plan) };
        if !done.heap {
            tracing::warn!("constant buffer alignment: the material constant heap's code differs or no room for ours, left as it is");
        }
        if let Some(v) = plan.view_block.filter(|v| v.expect.len() == v.write.len() && there(&read, v.rva, v.expect)) {
            // SAFETY: the checked place, before any title code runs.
            done.view_block = unsafe { put(base + v.rva, v.write) };
        }
    }
    for s in &plan.pool {
        if s.expect.len() != s.write.len() || !there(&read, s.rva, s.expect) {
            tracing::warn!(place = s.name, rva = format_args!("{:#x}", s.rva), "constant buffer alignment: bytes differ, left as they are");
            continue;
        }
        // SAFETY: the checked place, before any title code runs.
        if unsafe { put(base + s.rva, s.write) } {
            done.pool += 1;
        }
    }
    tracing::info!(level, pool = done.pool, view_block = done.view_block, heap = done.heap, "the title's constant buffers at 256 bytes (VICTORY_CBV_ALIGN)");
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(size: usize, put: &[(usize, &[u8])]) -> Vec<u8> {
        let mut image = vec![0u8; size];
        for &(at, bytes) in put {
            image[at..at + bytes.len()].copy_from_slice(bytes);
        }
        image
    }

    const MOV16: &[u8] = &[0x41, 0xb8, 0x10, 0, 0, 0];
    const MOV256: &[u8] = &[0x41, 0xb8, 0, 1, 0, 0];

    #[test]
    fn the_pool_places_change_one_by_one() {
        let mut im = image(0x100, &[(0x10, MOV16), (0x30, MOV16), (0x50, &[0x41, 0xb8, 0x20, 0, 0, 0])]);
        let plan = Plan {
            pool: [0x10, 0x30, 0x50].iter().map(|&rva| Swap { name: "p", rva, expect: MOV16, write: MOV256 }).collect(),
            ..Plan::default()
        };
        let base = im.as_mut_ptr() as usize;
        // SAFETY: our own buffer, which nothing runs.
        let done = unsafe { install(base, im.len(), 1, &plan) };
        assert_eq!(done, Installed { pool: 2, view_block: false, heap: false });
        assert_eq!(&im[0x10..0x16], MOV256);
        assert_eq!(&im[0x30..0x36], MOV256);
        assert_eq!(&im[0x50..0x56], &[0x41, 0xb8, 0x20, 0, 0, 0]);
    }
}
