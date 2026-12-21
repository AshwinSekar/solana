use {
    common::{create_sysvar_account, create_test_account_with_authorized},
    solana_account::{AccountSharedData, ReadableAccount, WritableAccount},
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_program_runtime::{
        invoke_context::mock_process_instruction_with_feature_set,
        program_cache::entry::ProgramCacheEntry, solana_sbpf::program::BuiltinFunctionDefinition,
    },
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::{native_loader, system_program, sysvar},
    solana_svm_feature_set::SVMFeatureSet,
    solana_vote::ml_dsa::{PUBLIC_KEY_BYTES, register_ml_dsa_44, registration_address},
    solana_vote_program::{id, vote_processor::Entrypoint},
    std::sync::Arc,
};

mod common;

type Accounts = Vec<(Pubkey, AccountSharedData)>;

fn fixture(shared_funder: bool, prefunded: u64) -> (Instruction, Accounts) {
    let (vote, _, withdrawer, state) = create_test_account_with_authorized();
    let funder = if shared_funder {
        withdrawer
    } else {
        Pubkey::new_unique()
    };
    let ix = register_ml_dsa_44(&vote, &withdrawer, &funder, &[7; PUBLIC_KEY_BYTES]);
    let mut system = AccountSharedData::empty(1, &native_loader::ID);
    system.set_executable(true);
    let mut accounts = vec![
        (vote, state),
        (
            registration_address(&vote).0,
            AccountSharedData::empty(prefunded, &system_program::ID),
        ),
        (
            funder,
            AccountSharedData::empty(100_000_000, &system_program::ID),
        ),
        (system_program::ID, system),
        (sysvar::rent::ID, create_sysvar_account(&Rent::default())),
    ];
    if !shared_funder {
        accounts.push((withdrawer, AccountSharedData::empty(1, &system_program::ID)));
    }
    (ix, accounts)
}

fn process(
    ix: &Instruction,
    accounts: &Accounts,
    enabled: bool,
    expected: Result<(), InstructionError>,
) -> Vec<AccountSharedData> {
    mock_process_instruction_with_feature_set(
        &id(),
        &ix.data,
        accounts.clone(),
        ix.accounts.clone(),
        expected,
        Entrypoint::register,
        |ctx| {
            ctx.program_cache_for_tx_batch.replenish(
                system_program::ID,
                Arc::new(ProgramCacheEntry::new_builtin(
                    solana_system_program::system_processor::Entrypoint::register,
                )),
            );
        },
        |_| {},
        &SVMFeatureSet {
            register_ml_dsa_44: enabled,
            ..SVMFeatureSet::all_enabled()
        },
    )
}

#[test]
fn test_register_ml_dsa_44_create_retry_and_rotate() {
    let rent = Rent::default().minimum_balance(PUBLIC_KEY_BYTES);
    for (shared_funder, prefunded) in [(true, 0), (false, 200), (false, rent.saturating_add(7))] {
        let (mut ix, mut accounts) = fixture(shared_funder, prefunded);
        assert_eq!(&ix.data[..4], &[21, 0, 0, 0]);
        assert_eq!(ix.data.len(), 1316);
        ix.data.push(9); // Trailing bytes are ignored.
        let result = process(&ix, &accounts, true, Ok(()));
        assert_eq!(result[0], accounts[0].1);
        assert_eq!(result[1].data(), &[7; PUBLIC_KEY_BYTES]);
        assert_eq!(result[1].owner(), &id());
        assert_eq!(result[1].lamports(), rent.max(prefunded));
        assert_eq!(
            result[2].lamports(),
            100_000_000u64.saturating_sub(rent.saturating_sub(prefunded))
        );

        accounts[1].1 = result[1].clone();
        accounts[2].1 = result[2].clone();
        assert_eq!(process(&ix, &accounts, true, Ok(())), result);
        ix.data[4..1316].fill(11);
        let rotated = process(&ix, &accounts, true, Ok(()));
        assert_eq!(rotated[0], result[0]);
        assert_eq!(rotated[1].data(), &[11; PUBLIC_KEY_BYTES]);
        assert_eq!(rotated[2], result[2]);
    }
}

#[test]
fn test_register_ml_dsa_44_gate_encoding_and_authority() {
    use InstructionError::*;
    let (ix, accounts) = fixture(false, 0);
    process(&ix, &accounts, false, Err(InvalidInstructionData));
    let mut short = ix.clone();
    short.data.pop();
    process(&short, &accounts, true, Err(InvalidInstructionData));
    for index in [2, 3] {
        let mut unsigned = ix.clone();
        unsigned.accounts[index].is_signer = false;
        process(&unsigned, &accounts, true, Err(MissingRequiredSignature));
    }
    let mut wrong = ix.clone();
    wrong.accounts[2].pubkey = wrong.accounts[3].pubkey;
    process(&wrong, &accounts, true, Err(MissingRequiredSignature));
    let mut wrong = ix.clone();
    wrong.accounts[1].pubkey = Pubkey::new_unique();
    process(&wrong, &accounts, true, Err(InvalidSeeds));
    let mut readonly = ix.clone();
    readonly.accounts[1].is_writable = false;
    process(&readonly, &accounts, true, Err(InvalidArgument));
    let mut wrong_program = ix.clone();
    wrong_program.accounts[4].pubkey = Pubkey::new_unique();
    process(&wrong_program, &accounts, true, Err(IncorrectProgramId));
    let mut underfunded = accounts.clone();
    underfunded[2].1.set_lamports(1);
    // The System Program rejects the rent top-up with ResultWithNegativeLamports.
    process(&ix, &underfunded, true, Err(Custom(1)));
}

#[test]
fn test_register_ml_dsa_44_rejects_malformed_state() {
    use InstructionError::*;
    let (ix, mut accounts) = fixture(false, 0);
    accounts[1].1 = AccountSharedData::new_with_data(1, vec![1; 5], &id());
    process(&ix, &accounts, true, Err(InvalidAccountData));
    accounts[1].1 = AccountSharedData::new_with_data(1, vec![1; 5], &system_program::ID);
    process(&ix, &accounts, true, Err(InvalidAccountData));
    accounts[1].1 = AccountSharedData::empty(1, &Pubkey::new_unique());
    process(&ix, &accounts, true, Err(InvalidAccountOwner));
    accounts[1].1 = AccountSharedData::empty(1, &system_program::ID);
    accounts[0].1.set_data_from_slice(&[0; PUBLIC_KEY_BYTES]);
    process(&ix, &accounts, true, Err(InvalidAccountData));
    accounts[0].1.set_data_from_slice(&[2, 0, 0, 0]);
    process(&ix, &accounts, true, Err(InvalidAccountData));
}
