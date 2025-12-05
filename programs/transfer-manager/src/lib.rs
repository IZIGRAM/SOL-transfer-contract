#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::format;
use core::convert::TryInto;

use borsh::{BorshDeserialize, BorshSerialize};
use solana_program::{
    account_info::{next_account_info, AccountInfo},
    entrypoint,
    entrypoint::ProgramResult,
    msg,
    program::{invoke, invoke_signed},
    program_error::ProgramError,
    program_pack::Pack,
    pubkey::Pubkey,
    system_instruction,
    system_program,
    sysvar::{rent::Rent, Sysvar},
};
use spl_token::state::Account as TokenAccount;

entrypoint!(process_instruction);

const CONFIG_SEED: &[u8] = b"transfer-manager-config";
const MAX_BPS: u16 = 10_000;

#[derive(BorshSerialize, BorshDeserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferManagerConfig {
    pub admin: Pubkey,
    pub fee_recipient: Pubkey,
    pub fee_bps: u16,
    pub bump: u8,
}

impl TransferManagerConfig {
    pub const LEN: usize = 32 + 32 + 2 + 1;
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferManagerError {
    InvalidFeeBps = 0,
    InvalidAuthority = 1,
    InvalidFeeRecipientAccount = 2,
    AmountTooSmall = 3,
    IncorrectConfigAccount = 4,
    InvalidTokenOwner = 5,
    InvalidTokenMint = 6,
    FeeRecipientMissing = 7,
}

impl From<TransferManagerError> for ProgramError {
    fn from(e: TransferManagerError) -> Self {
        ProgramError::Custom(e as u32)
    }
}

pub enum TransferManagerInstruction {
    Initialize {
        fee_recipient: Pubkey,
        fee_bps: u16,
    },
    SetFeeRecipient {
        fee_recipient: Pubkey,
    },
    SetFeeBps {
        fee_bps: u16,
    },
    TransferSol {
        amount: u64,
    },
    TransferSpl {
        amount: u64,
    },
}

impl TransferManagerInstruction {
    pub fn unpack(input: &[u8]) -> Result<Self, ProgramError> {
        let (tag, rest) = input.split_first().ok_or(ProgramError::InvalidInstructionData)?;
        Ok(match tag {
            0 => {
                let (fee_recipient, fee_bps) = Self::unpack_pubkey_u16(rest)?;
                Self::Initialize {
                    fee_recipient,
                    fee_bps,
                }
            }
            1 => {
                let fee_recipient = Self::unpack_pubkey(rest)?;
                Self::SetFeeRecipient { fee_recipient }
            }
            2 => {
                let fee_bps = Self::unpack_u16(rest)?;
                Self::SetFeeBps { fee_bps }
            }
            3 => {
                let amount = Self::unpack_u64(rest)?;
                Self::TransferSol { amount }
            }
            4 => {
                let amount = Self::unpack_u64(rest)?;
                Self::TransferSpl { amount }
            }
            _ => return Err(ProgramError::InvalidInstructionData),
        })
    }

    fn unpack_pubkey(data: &[u8]) -> Result<Pubkey, ProgramError> {
        if data.len() != 32 {
            return Err(ProgramError::InvalidInstructionData);
        }
        Ok(Pubkey::new(data))
    }

    fn unpack_pubkey_u16(data: &[u8]) -> Result<(Pubkey, u16), ProgramError> {
        if data.len() != 34 {
            return Err(ProgramError::InvalidInstructionData);
        }
        let fee_recipient = Pubkey::new(&data[..32]);
        let fee_bps = u16::from_le_bytes(data[32..34].try_into().unwrap());
        Ok((fee_recipient, fee_bps))
    }

    fn unpack_u16(data: &[u8]) -> Result<u16, ProgramError> {
        if data.len() != 2 {
            return Err(ProgramError::InvalidInstructionData);
        }
        Ok(u16::from_le_bytes(data.try_into().unwrap()))
    }

    fn unpack_u64(data: &[u8]) -> Result<u64, ProgramError> {
        if data.len() != 8 {
            return Err(ProgramError::InvalidInstructionData);
        }
        Ok(u64::from_le_bytes(data.try_into().unwrap()))
    }
}

pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let instruction = TransferManagerInstruction::unpack(instruction_data)?;
    match instruction {
        TransferManagerInstruction::Initialize { fee_recipient, fee_bps } => {
            process_initialize(program_id, accounts, fee_recipient, fee_bps)
        }
        TransferManagerInstruction::SetFeeRecipient { fee_recipient } => {
            process_set_fee_recipient(program_id, accounts, fee_recipient)
        }
        TransferManagerInstruction::SetFeeBps { fee_bps } => {
            process_set_fee_bps(program_id, accounts, fee_bps)
        }
        TransferManagerInstruction::TransferSol { amount } => {
            process_transfer_sol(program_id, accounts, amount)
        }
        TransferManagerInstruction::TransferSpl { amount } => {
            process_transfer_spl(program_id, accounts, amount)
        }
    }
}

fn process_initialize(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    fee_recipient: Pubkey,
    fee_bps: u16,
) -> ProgramResult {
    if fee_bps > MAX_BPS {
        return Err(TransferManagerError::InvalidFeeBps.into());
    }
    if fee_recipient == Pubkey::default() {
        return Err(TransferManagerError::FeeRecipientMissing.into());
    }

    let account_info_iter = &mut accounts.iter();
    let payer = next_account_info(account_info_iter)?;
    let admin = next_account_info(account_info_iter)?;
    let config_account = next_account_info(account_info_iter)?;
    let system_program_info = next_account_info(account_info_iter)?;

    if !payer.is_signer || !admin.is_signer {
        return Err(TransferManagerError::InvalidAuthority.into());
    }
    if system_program_info.key != &system_program::ID {
        return Err(ProgramError::IncorrectProgramId);
    }

    let (expected_config, bump) = Pubkey::find_program_address(&[CONFIG_SEED], program_id);
    if config_account.key != &expected_config {
        return Err(TransferManagerError::IncorrectConfigAccount.into());
    }
    if config_account.owner != &system_program::ID {
        return Err(ProgramError::AccountAlreadyInitialized);
    }

    let rent = Rent::get()?;
    let required_lamports = rent.minimum_balance(TransferManagerConfig::LEN);
    let bump_seed = &[bump];
    let signer_seeds: &[&[u8]] = &[CONFIG_SEED, bump_seed];

    invoke_signed(
        &system_instruction::create_account(
            payer.key,
            config_account.key,
            required_lamports,
            TransferManagerConfig::LEN as u64,
            program_id,
        ),
        &[payer.clone(), config_account.clone()],
        &[signer_seeds],
    )?;

    let config = TransferManagerConfig {
        admin: *admin.key,
        fee_recipient,
        fee_bps,
        bump,
    };

    config
        .serialize(&mut &mut config_account.data.borrow_mut()[..])
        .map_err(|_| ProgramError::AccountDataTooSmall)?;

    Ok(())
}

fn process_set_fee_recipient(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    fee_recipient: Pubkey,
) -> ProgramResult {
    if fee_recipient == Pubkey::default() {
        return Err(TransferManagerError::FeeRecipientMissing.into());
    }

    let account_info_iter = &mut accounts.iter();
    let admin = next_account_info(account_info_iter)?;
    let config_account = next_account_info(account_info_iter)?;

    if !admin.is_signer {
        return Err(TransferManagerError::InvalidAuthority.into());
    }

    let mut config = load_config(program_id, config_account)?;
    assert_config_address(program_id, config_account.key, config.bump)?;
    if config.admin != *admin.key {
        return Err(TransferManagerError::InvalidAuthority.into());
    }

    config.fee_recipient = fee_recipient;
    config
        .serialize(&mut &mut config_account.data.borrow_mut()[..])
        .map_err(|_| ProgramError::AccountDataTooSmall)?;

    Ok(())
}

fn process_set_fee_bps(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    fee_bps: u16,
) -> ProgramResult {
    if fee_bps > MAX_BPS {
        return Err(TransferManagerError::InvalidFeeBps.into());
    }

    let account_info_iter = &mut accounts.iter();
    let admin = next_account_info(account_info_iter)?;
    let config_account = next_account_info(account_info_iter)?;

    if !admin.is_signer {
        return Err(TransferManagerError::InvalidAuthority.into());
    }

    let mut config = load_config(program_id, config_account)?;
    assert_config_address(program_id, config_account.key, config.bump)?;
    if config.admin != *admin.key {
        return Err(TransferManagerError::InvalidAuthority.into());
    }

    config.fee_bps = fee_bps;
    config
        .serialize(&mut &mut config_account.data.borrow_mut()[..])
        .map_err(|_| ProgramError::AccountDataTooSmall)?;

    Ok(())
}

fn process_transfer_sol(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    amount: u64,
) -> ProgramResult {
    if amount == 0 {
        return Err(TransferManagerError::AmountTooSmall.into());
    }

    let account_info_iter = &mut accounts.iter();
    let sender = next_account_info(account_info_iter)?;
    let recipient = next_account_info(account_info_iter)?;
    let fee_account = next_account_info(account_info_iter)?;
    let config_account = next_account_info(account_info_iter)?;
    let system_program_info = next_account_info(account_info_iter)?;

    if !sender.is_signer {
        return Err(TransferManagerError::InvalidAuthority.into());
    }
    if system_program_info.key != &system_program::ID {
        return Err(ProgramError::IncorrectProgramId);
    }

    let config = load_config(program_id, config_account)?;
    assert_config_address(program_id, config_account.key, config.bump)?;
    if fee_account.key != &config.fee_recipient {
        return Err(TransferManagerError::InvalidFeeRecipientAccount.into());
    }

    let (fee, net) = calc_fee(amount, config.fee_bps)?;

    if net > 0 {
        invoke(
            &system_instruction::transfer(sender.key, recipient.key, net),
            &[sender.clone(), recipient.clone(), system_program_info.clone()],
        )?;
    }
    if fee > 0 {
        invoke(
            &system_instruction::transfer(sender.key, fee_account.key, fee),
            &[sender.clone(), fee_account.clone(), system_program_info.clone()],
        )?;
    }

    Ok(())
}

fn process_transfer_spl(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    amount: u64,
) -> ProgramResult {
    if amount == 0 {
        return Err(TransferManagerError::AmountTooSmall.into());
    }

    let account_info_iter = &mut accounts.iter();
    let authority = next_account_info(account_info_iter)?;
    let source_token = next_account_info(account_info_iter)?;
    let destination_token = next_account_info(account_info_iter)?;
    let fee_token = next_account_info(account_info_iter)?;
    let config_account = next_account_info(account_info_iter)?;
    let token_program_info = next_account_info(account_info_iter)?;

    if !authority.is_signer {
        return Err(TransferManagerError::InvalidAuthority.into());
    }
    if token_program_info.key != &spl_token::ID {
        return Err(ProgramError::IncorrectProgramId);
    }

    let config = load_config(program_id, config_account)?;
    assert_config_address(program_id, config_account.key, config.bump)?;

    let source_state = TokenAccount::unpack(&source_token.data.borrow())?;
    let destination_state = TokenAccount::unpack(&destination_token.data.borrow())?;
    let fee_state = TokenAccount::unpack(&fee_token.data.borrow())?;

    if source_state.owner != *authority.key {
        return Err(TransferManagerError::InvalidAuthority.into());
    }
    if destination_state.mint != source_state.mint || fee_state.mint != source_state.mint {
        return Err(TransferManagerError::InvalidTokenMint.into());
    }
    if fee_state.owner != config.fee_recipient {
        return Err(TransferManagerError::InvalidFeeRecipientAccount.into());
    }

    let (fee, net) = calc_fee(amount, config.fee_bps)?;

    if net > 0 {
        let ix = spl_token::instruction::transfer(
            token_program_info.key,
            source_token.key,
            destination_token.key,
            authority.key,
            &[],
            net,
        )?;
        invoke(
            &ix,
            &[source_token.clone(), destination_token.clone(), authority.clone(), token_program_info.clone()],
        )?;
    }

    if fee > 0 {
        let ix = spl_token::instruction::transfer(
            token_program_info.key,
            source_token.key,
            fee_token.key,
            authority.key,
            &[],
            fee,
        )?;
        invoke(
            &ix,
            &[source_token.clone(), fee_token.clone(), authority.clone(), token_program_info.clone()],
        )?;
    }

    Ok(())
}

fn load_config(program_id: &Pubkey, config_account: &AccountInfo) -> Result<TransferManagerConfig, ProgramError> {
    if config_account.owner != program_id {
        return Err(ProgramError::IncorrectProgramId);
    }
    TransferManagerConfig::try_from_slice(&config_account.data.borrow())
        .map_err(|_| ProgramError::InvalidAccountData)
}

fn assert_config_address(program_id: &Pubkey, config_key: &Pubkey, bump: u8) -> ProgramResult {
    let bump_seed = &[bump];
    let seeds: &[&[u8]] = &[CONFIG_SEED, bump_seed];
    let derived = Pubkey::create_program_address(seeds, program_id)?;
    if config_key != &derived {
        return Err(TransferManagerError::IncorrectConfigAccount.into());
    }
    Ok(())
}

fn calc_fee(amount: u64, fee_bps: u16) -> Result<(u64, u64), ProgramError> {
    let multiplier = u64::from(fee_bps);
    let numerator = amount
        .checked_mul(multiplier)
        .ok_or(ProgramError::InvalidInstructionData)?;
    let fee = numerator / u64::from(MAX_BPS);
    let net = amount
        .checked_sub(fee)
        .ok_or(ProgramError::InvalidInstructionData)?;
    Ok((fee, net))
}
