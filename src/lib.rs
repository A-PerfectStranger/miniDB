//! `miniDB`: motor de base de datos relacional construido desde cero en Rust.

pub mod command;
pub mod csv;
pub mod error;
pub mod executor;
mod files;
pub mod index;
pub mod inspect;
pub mod lexer;
pub mod parser;
pub mod planner;
pub mod repl;
pub mod storage;
pub mod transactions;
