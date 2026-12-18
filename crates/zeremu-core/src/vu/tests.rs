use super::*;

const NOP_U: u32 = 0x0000_02FF;
const NOP_L: u32 = 0x8000_033C;
const E_BIT: u32 = 1 << 30;
const XYZW: u32 = 0xF << 21;

/// Monta o programa (pares upper, lower) na memória de código.
fn code(prog: &[(u32, u32)]) -> Vec<u8> {
    let mut c = vec![0u8; 0x4000];
    for (i, (u, l)) in prog.iter().enumerate() {
        c[i * 8..i * 8 + 4].copy_from_slice(&l.to_le_bytes());
        c[i * 8 + 4..i * 8 + 8].copy_from_slice(&u.to_le_bytes());
    }
    c
}

fn run(prog: &[(u32, u32)], data: &mut [u8], gs: Option<&mut Gs>) -> Vu {
    let c = code(prog);
    let mut vu = Vu::default();
    let mut io = VuIo {
        code: &c,
        data,
        gs,
        top: 0,
        itop: 0,
    };
    vu.run(Some(0), &mut io);
    vu
}

fn word(data: &[u8], i: usize) -> f32 {
    f32::from_bits(u32::from_le_bytes(
        data[i * 4..i * 4 + 4].try_into().unwrap(),
    ))
}

#[test]
fn load_add_store_and_stop_on_e_bit() {
    let mut data = vec![0u8; 0x4000];
    for (k, v) in [1.0f32, 2.0, 3.0, 4.0].iter().enumerate() {
        data[k * 4..k * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    let add = XYZW | (1 << 16) | (1 << 11) | (2 << 6) | 0x28;
    let lq = XYZW | (1 << 16);
    let sq = (1 << 25) | XYZW | (2 << 11) | 1;
    let vu = run(
        &[
            (NOP_U, lq),
            (add, NOP_L),
            (NOP_U | E_BIT, sq),
            (NOP_U, NOP_L),
        ],
        &mut data,
        None,
    );
    assert_eq!(
        [
            word(&data, 4),
            word(&data, 5),
            word(&data, 6),
            word(&data, 7)
        ],
        [2.0, 4.0, 6.0, 8.0]
    );
    assert_eq!(vu.steps, 4);
}

#[test]
fn integer_loop_with_branch_delay_slot() {
    let mut data = vec![0u8; 0x4000];
    let iaddiu = (0x08 << 25) | (1 << 16) | 3; // vi1 = 3
    let isubiu = (0x09 << 25) | (1 << 16) | (1 << 11) | 1; // vi1 -= 1
    let iaddiu2 = (0x08 << 25) | (2 << 16) | (2 << 11) | 1; // vi2 += 1 (no delay slot)
    let ibne = (0x29 << 25) | (1 << 11) | (0x7FE); // volta 2 instruções
    let vu = run(
        &[
            (NOP_U, iaddiu),
            (NOP_U, isubiu),
            (NOP_U, ibne),
            (NOP_U, iaddiu2),
            (NOP_U | E_BIT, NOP_L),
            (NOP_U, NOP_L),
        ],
        &mut data,
        None,
    );
    assert_eq!(vu.vi[1], 0);
    assert_eq!(vu.vi[2], 3);
}

#[test]
fn xgkick_sends_packet_to_gs() {
    let mut data = vec![0u8; 0x4000];
    // GIFtag NLOOP=1 EOP A+D, depois FINISH
    let tag: u128 = 1 | (1 << 15) | (1 << 60) | (0xE << 64);
    let ad: u128 = 0x61 << 64;
    data[0..16].copy_from_slice(&tag.to_le_bytes());
    data[16..32].copy_from_slice(&ad.to_le_bytes());
    let xgkick = 0x8000_0000 | 0x6FC; // ext 0x6C
    let mut gs = Gs::default();
    gs.imr = 0;
    let vu = run(
        &[(NOP_U | E_BIT, xgkick), (NOP_U, NOP_L)],
        &mut data,
        Some(&mut gs),
    );
    assert_eq!(vu.kicks, 1);
    assert_ne!(gs.csr & 2, 0);
}

#[test]
fn macro_add_and_ctc2_cfc2_round_trip() {
    let mut vu = Vu::new(0x1000, 0x1000);
    vu.set_vf_bits(
        1,
        u128::from(2.0f32.to_bits()) | (u128::from(3.0f32.to_bits()) << 96),
    );
    vu.set_vf_bits(2, u128::from(5.0f32.to_bits()));
    let code = vec![0u8; 0x1000];
    let mut data = vec![0u8; 0x1000];
    let mut io = VuIo {
        code: &code,
        data: &mut data,
        gs: None,
        top: 0,
        itop: 0,
    };
    // VADD.xw vf3, vf1, vf2
    let vadd = (0x9 << 21) | (2 << 16) | (1 << 11) | (3 << 6) | 0x28;
    assert_eq!(vu.macro_op(vadd, &mut io), None);
    assert_eq!(vu.vf[3], [7.0, 0.0, 0.0, 3.0]);
    vu.ctrl_write(5, 0x1234);
    assert_eq!(vu.ctrl_read(5), 0x1234);
    // VCALLMS 0x10
    assert_eq!(vu.macro_op((0x10 << 6) | 0x38, &mut io), Some(0x80));
}

#[test]
fn q_keeps_the_old_value_until_the_divider_finishes() {
    let mut data = vec![0u8; 0x4000];
    for (k, v) in [6.0f32, 2.0, 0.0, 1.0].iter().enumerate() {
        data[k * 4..k * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    let lq = XYZW | (1 << 16);
    // DIV Q, vf1x, vf1y
    let div = 0x8000_0000 | (1 << 23) | (1 << 16) | (1 << 11) | 0x3BC;
    let waitq = 0x8000_03BF;
    // MULq vfN, vf1, Q
    let mulq = |fd: u32| XYZW | (1 << 11) | (fd << 6) | 0x1C;
    let vu = run(
        &[
            (NOP_U, lq),
            (NOP_U, div),
            (mulq(2), NOP_L),
            (NOP_U, waitq),
            (mulq(3) | E_BIT, NOP_L),
            (NOP_U, NOP_L),
        ],
        &mut data,
        None,
    );
    assert_eq!(vu.vf[2][0], 0.0, "Q ainda é o antigo logo após o DIV");
    assert_eq!(vu.vf[3][0], 18.0, "WAITQ espera o resultado");
}

#[test]
fn clip_flag_reads_lag_four_cycles_behind() {
    let mut data = vec![0u8; 0x4000];
    // vf1 = (2, 0, 0, 1): x fora de +w
    for (k, v) in [2.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
        data[k * 4..k * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    let lq = XYZW | (1 << 16);
    // CLIPw.xyz vf1, vf1
    let clip = (0x7 << 21) | (1 << 16) | (1 << 11) | 0x1FF;
    // FCGET vi2 / vi3
    let fcget = |it: u32| (0x1C << 25) | (it << 16);
    let vu = run(
        &[
            (NOP_U, lq),
            (clip, NOP_L),
            (NOP_U, fcget(2)),
            (NOP_U, NOP_L),
            (NOP_U, NOP_L),
            (NOP_U | E_BIT, fcget(3)),
            (NOP_U, NOP_L),
        ],
        &mut data,
        None,
    );
    assert_eq!(vu.vi[2], 0);
    assert_eq!(vu.vi[3], 1);
}

#[test]
fn reading_a_busy_register_stalls_so_older_flags_become_visible() {
    let mut data = vec![0u8; 0x4000];
    for (k, v) in [2.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
        data[k * 4..k * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    let lq = XYZW | (1 << 16);
    let clip = (0x7 << 21) | (1 << 16) | (1 << 11) | 0x1FF;
    // ADD.xyzw fd, fs, ft
    let add = |fd: u32, fs: u32, ft: u32| XYZW | (ft << 16) | (fs << 11) | (fd << 6) | 0x28;
    let fcget = |it: u32| (0x1C << 25) | (it << 16);
    let vu = run(
        &[
            (NOP_U, lq),
            (clip, NOP_L),
            (add(2, 1, 1), NOP_L),
            // Lê vf2 logo depois de escrito: trava 3 ciclos e o CLIP já aparece.
            (add(3, 2, 0) | E_BIT, fcget(2)),
            (NOP_U, NOP_L),
        ],
        &mut data,
        None,
    );
    assert_eq!(vu.vi[2], 1);
    assert_eq!(vu.vf[3][0], 4.0);
}

#[test]
fn vu0_waits_on_m_bit_loop_until_the_ee_releases_it() {
    // Como no Crash Twinsanity: o VU0 gira num laço com o bit M esperando vi1 <= 0; o EE
    // carrega vf1, zera vi1 com `ctc2.i` e o VU0 segue para gravar vf1 na memória.
    const M_BIT: u32 = 1 << 29;
    let ibgtz_vi1_self = 0x5A00_0FFF;
    let iaddiu_vi1_10 = 0x1001_080A;
    let sqi_vf1_vi2 = 0x81E2_0B7D;
    let c = code(&[
        (NOP_U | M_BIT, ibgtz_vi1_self),
        (NOP_U, NOP_L),
        (NOP_U, iaddiu_vi1_10),
        (NOP_U | E_BIT, sqi_vf1_vi2),
        (NOP_U, NOP_L),
    ]);
    let mut data = vec![0u8; 0x1000];
    let mut vu = Vu::new(0x1000, 0x1000);
    vu.ctrl_write(1, 1);
    vu.ctrl_write(2, 4);
    let mut io = VuIo {
        code: &c,
        data: &mut data,
        gs: None,
        top: 0,
        itop: 0,
    };
    vu.start(Some(0));
    vu.resume(&mut io, true);
    vu.follow(&mut io, 50);
    assert!(vu.is_running(), "ainda esperando o EE");

    let v = [1.0f32, 2.0, 3.0, 4.0]
        .iter()
        .rev()
        .fold(0u128, |acc, x| (acc << 32) | u128::from(x.to_bits()));
    vu.set_vf_bits(1, v);
    vu.sync_m(&mut io);
    vu.ctrl_write(1, 0);
    vu.follow(&mut io, 100);

    assert!(!vu.is_running());
    assert_eq!(vu.vi[1], 10);
    assert_eq!(
        [
            word(&data, 16),
            word(&data, 17),
            word(&data, 18),
            word(&data, 19)
        ],
        [1.0, 2.0, 3.0, 4.0]
    );
}

#[test]
fn vu0_wait_loop_costs_no_steps_and_a_forced_finish_gives_up_at_once() {
    const M_BIT: u32 = 1 << 29;
    let ibgtz_vi1_self = 0x5A00_0FFF;
    let c = code(&[(NOP_U | M_BIT, ibgtz_vi1_self), (NOP_U, NOP_L)]);
    let mut data = vec![0u8; 0x1000];
    let mut vu = Vu::new(0x1000, 0x1000);
    vu.ctrl_write(1, 1);
    let mut io = VuIo {
        code: &c,
        data: &mut data,
        gs: None,
        top: 0,
        itop: 0,
    };
    vu.start(Some(0));
    vu.follow(&mut io, 1_000_000);
    assert!(vu.is_running(), "segue esperando o EE");
    assert!(vu.steps < 10, "não girou um milhão de vezes: {}", vu.steps);

    // Esperar o fim com vi1 ainda > 0 é um impasse: desiste sem gastar `MAX_STEPS`.
    vu.resume(&mut io, false);
    assert!(!vu.is_running());
    assert!(vu.steps < 10, "{}", vu.steps);
}
