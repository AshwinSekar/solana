//! SIMD-0772 registration ABI, shared until the SDK exposes the instruction.
use {
    solana_instruction::{AccountMeta, Instruction},
    solana_pubkey::Pubkey,
    solana_sdk_ids::{system_program, vote},
};

pub const REGISTER_ML_DSA_44: u32 = 21;
pub const PUBLIC_KEY_BYTES: usize = 1312;
pub const REGISTRATION_SEED: &[u8] = b"ML-DSA-44";

pub fn registration_address(vote: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[vote.as_ref(), REGISTRATION_SEED], &vote::ID)
}

pub fn register_ml_dsa_44(
    vote: &Pubkey,
    withdrawer: &Pubkey,
    funder: &Pubkey,
    key: &[u8; PUBLIC_KEY_BYTES],
) -> Instruction {
    let mut data = Vec::with_capacity(4 + PUBLIC_KEY_BYTES);
    data.extend_from_slice(&REGISTER_ML_DSA_44.to_le_bytes());
    data.extend_from_slice(key);
    Instruction {
        program_id: vote::ID,
        accounts: vec![
            AccountMeta::new_readonly(*vote, false),
            AccountMeta::new(registration_address(vote).0, false),
            AccountMeta::new_readonly(*withdrawer, true),
            AccountMeta::new(*funder, true),
            AccountMeta::new_readonly(system_program::ID, false),
        ],
        data,
    }
}
