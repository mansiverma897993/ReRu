// SPDX-License-Identifier: AGPL-3.0-only
use std::fs;
use std::io;
use std::path::Path;

pub struct Argument {
    pub value: Vec<u8>,
    pub line: Option<usize>,
}

pub fn read(path: &Path) -> io::Result<Vec<Argument>> {
    let contents = fs::read(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("could not read configuration file: {error}"),
        )
    })?;
    let mut arguments = Vec::new();

    for (line_index, line) in contents.split(|byte| *byte == b'\n').enumerate() {
        let line_number = line_index + 1;
        let tokens = tokenize(line).map_err(|message| error_at(line_number, message))?;
        if tokens.is_empty() {
            continue;
        }

        let keyword = std::str::from_utf8(&tokens[0])
            .map_err(|_| error_at(line_number, "invalid configuration keyword"))?;
        let (flag, value_count) = match keyword.to_ascii_lowercase().as_str() {
            "port" => ("--port", 1),
            "bind" => ("--bind", 1),
            "snapshot" => ("--snapshot", 1),
            "appendonly" => ("--appendonly", 1),
            "dir" => ("--dir", 1),
            "dbfilename" => ("--dbfilename", 1),
            "replicaof" => ("--replicaof", 2),
            "requirepass" => ("--requirepass", 1),
            "requirepass-file" => ("--requirepass-file", 1),
            "masterauth" => ("--masterauth", 1),
            "masterauth-file" => ("--masterauth-file", 1),
            "maxmemory" => ("--maxmemory", 1),
            "maxmemory-policy" => ("--maxmemory-policy", 1),
            "maxclients" => ("--maxclients", 1),
            "cluster-node" => ("--cluster-node", 1),
            "cluster-state" => ("--cluster-state", 1),
            _ => return Err(error_at(line_number, "unknown configuration keyword")),
        };
        if tokens.len() != value_count + 1 {
            return Err(error_at(
                line_number,
                format!("wrong number of arguments for '{keyword}'"),
            ));
        }

        arguments.push(Argument {
            value: flag.as_bytes().to_vec(),
            line: Some(line_number),
        });
        arguments.extend(tokens.into_iter().skip(1).map(|value| Argument {
            value,
            line: Some(line_number),
        }));
    }

    Ok(arguments)
}

pub fn error_at(line: usize, message: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("configuration file line {line}: {message}"),
    )
}

pub fn invalid(line: Option<usize>, message: impl std::fmt::Display) -> io::Error {
    match line {
        Some(line) => error_at(line, message),
        None => io::Error::new(io::ErrorKind::InvalidInput, message.to_string()),
    }
}

pub fn add_line(error: io::Error, line: Option<usize>) -> io::Error {
    match line {
        Some(line) => error_at(line, error),
        None => error,
    }
}

fn tokenize(line: &[u8]) -> Result<Vec<Vec<u8>>, &'static str> {
    let mut tokens = Vec::new();
    let mut index = 0;

    while index < line.len() {
        while index < line.len() && line[index].is_ascii_whitespace() {
            index += 1;
        }
        if index == line.len() || line[index] == b'#' {
            break;
        }

        let quote = match line[index] {
            b'\'' | b'"' => {
                let quote = line[index];
                index += 1;
                Some(quote)
            }
            _ => None,
        };
        let mut token = Vec::new();

        if let Some(quote) = quote {
            let mut closed = false;
            while index < line.len() {
                let byte = line[index];
                index += 1;
                if byte == quote {
                    closed = true;
                    break;
                }
                if byte == b'\\' {
                    append_escape(line, &mut index, &mut token)?;
                } else {
                    token.push(byte);
                }
            }
            if !closed {
                return Err("unterminated quoted value");
            }
            if index < line.len() && !line[index].is_ascii_whitespace() && line[index] != b'#' {
                return Err("quoted value must be followed by whitespace or a comment");
            }
        } else {
            while index < line.len() && !line[index].is_ascii_whitespace() && line[index] != b'#' {
                token.push(line[index]);
                index += 1;
            }
        }

        tokens.push(token);
    }
    Ok(tokens)
}

fn append_escape(line: &[u8], index: &mut usize, output: &mut Vec<u8>) -> Result<(), &'static str> {
    let Some(&escaped) = line.get(*index) else {
        return Err("invalid escape in quoted value");
    };
    *index += 1;
    match escaped {
        b'\\' | b'\'' | b'"' => output.push(escaped),
        b'a' => output.push(0x07),
        b'b' => output.push(0x08),
        b'n' => output.push(b'\n'),
        b'r' => output.push(b'\r'),
        b't' => output.push(b'\t'),
        b'x' => {
            let digits = line
                .get(*index..*index + 2)
                .ok_or("invalid hexadecimal escape in quoted value")?;
            let hex = std::str::from_utf8(digits)
                .map_err(|_| "invalid hexadecimal escape in quoted value")?;
            let value = u8::from_str_radix(hex, 16)
                .map_err(|_| "invalid hexadecimal escape in quoted value")?;
            output.push(value);
            *index += 2;
        }
        _ => return Err("invalid escape in quoted value"),
    }
    Ok(())
}
