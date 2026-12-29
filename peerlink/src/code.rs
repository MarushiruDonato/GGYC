//! 短码：配对码和临时连接码都是 8 个字符，比如 `K7QM-3XFD`。
//!
//! 短码本身不含设备 ID。显示短码的一方用它推出一个临时身份（临时密钥）上线，输入短码的一方
//! 用同一个短码推出同一个临时身份，经信令服务器找到对方；连上之后再出示一个同样由短码推出、
//! 但和临时身份不同的口令，证明自己确实拿到了短码。
//!
//! 短码很短，口令和临时身份又都由它推出，不能当成长期密钥：要靠本机确认和及时换码。
//!
//! 临时身份和本机设备 ID 不是同一把密钥，所以它和主机端点同时在线不会互相挤掉。

use anyhow::{Result, bail};
use iroh::{EndpointId, SecretKey};

/// 短码长度（不含中间的短横线）。8 个字符约 1 万亿种组合。
pub const CODE_LEN: usize = 8;

/// 去掉了容易看混的 I、L、O、U 的 32 个字符（Crockford Base32）。
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// 短码的用途。同一个短码用在不同用途上推出的身份和口令都不同，互不通用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeKind {
    /// 配对：成功后双方把对方存进设备列表。
    Pair,
    /// 临时连接：连一次，不存设备。
    Temp,
}

impl CodeKind {
    fn context(self, what: &str) -> String {
        let kind = match self {
            CodeKind::Pair => "pair",
            CodeKind::Temp => "temp",
        };
        format!("ggyc short code v1 {kind} {what}")
    }
}

/// 规范化之后的短码：8 个字符，只含 [`ALPHABET`] 里的字符。
#[derive(Clone, PartialEq, Eq)]
pub struct ShortCode(String);

impl std::fmt::Debug for ShortCode {
    /// 短码就是钥匙，调试输出里不打印全文。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ShortCode({}-****)", &self.0[..4])
    }
}

impl ShortCode {
    /// 随机生成一个短码。
    pub fn generate() -> Self {
        // 借用密钥生成器取随机数，每个字节取低 5 位正好对应一个字符
        let random = SecretKey::generate().to_bytes();
        let code = random[..CODE_LEN].iter().map(|b| ALPHABET[(b & 31) as usize] as char).collect();
        Self(code)
    }

    /// 解析用户输入的短码：不分大小写，短横线和空白可有可无，O 当 0、I 和 L 当 1。
    pub fn parse(input: &str) -> Result<Self> {
        if input.contains(':') {
            bail!("这是旧版本的配对码，请两台机器都换成新版本后重新生成");
        }
        let mut code = String::with_capacity(CODE_LEN);
        for c in input.chars() {
            if c.is_whitespace() || matches!(c, '-' | '－' | '—' | '_') {
                continue;
            }
            let c = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                // 全角数字和字母也认
                c if ('０'..='９').contains(&c) || ('Ａ'..='Ｚ').contains(&c) || ('ａ'..='ｚ').contains(&c) => {
                    let half = char::from_u32(c as u32 - 0xFEE0).unwrap_or(c).to_ascii_uppercase();
                    match half {
                        'O' => '0',
                        'I' | 'L' => '1',
                        other => other,
                    }
                }
                other => other,
            };
            if !c.is_ascii() || !ALPHABET.contains(&(c as u8)) {
                bail!("码里有无效字符“{c}”，只会出现数字和字母");
            }
            code.push(c);
        }
        if code.len() != CODE_LEN {
            bail!("码应该是 {CODE_LEN} 个字符，现在是 {} 个", code.len());
        }
        Ok(Self(code))
    }

    /// 显示用的形式：`K7QM-3XFD`。
    pub fn display(&self) -> String {
        format!("{}-{}", &self.0[..4], &self.0[4..])
    }

    /// 不带短横线的形式，用来存盘。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 显示短码的一方用来临时上线的密钥。
    pub fn secret_key(&self, kind: CodeKind) -> SecretKey {
        SecretKey::from_bytes(&blake3::derive_key(&kind.context("identity"), self.0.as_bytes()))
    }

    /// 输入短码的一方要去找的临时身份。
    pub fn endpoint_id(&self, kind: CodeKind) -> EndpointId {
        self.secret_key(kind).public()
    }

    /// 连上之后出示的口令，和临时身份分开推导，两者不是同一个值。
    pub fn token(&self, kind: CodeKind) -> String {
        crate::store::to_hex(&blake3::derive_key(&kind.context("token"), self.0.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_codes_parse_back() {
        for _ in 0..50 {
            let code = ShortCode::generate();
            assert_eq!(code.as_str().len(), CODE_LEN);
            assert_eq!(ShortCode::parse(&code.display()).unwrap(), code);
        }
    }

    #[test]
    fn input_is_forgiving() {
        let code = ShortCode::parse("K7QM-3XFD").unwrap();
        assert_eq!(ShortCode::parse("k7qm3xfd").unwrap(), code);
        assert_eq!(ShortCode::parse(" k7qm 3xfd ").unwrap(), code);
        assert_eq!(ShortCode::parse("Ｋ７ＱＭ－３ＸＦＤ").unwrap(), code);
        assert_eq!(ShortCode::parse("1O2I-3L45").unwrap().as_str(), "10213145");
        assert!(ShortCode::parse("K7QM-3XF").is_err());
        assert!(ShortCode::parse("K7QM-3XFU").is_err());
        assert!(ShortCode::parse("abcd:1234").unwrap_err().to_string().contains("旧版本"));
    }

    #[test]
    fn identity_and_token_depend_on_kind() {
        let code = ShortCode::parse("K7QM-3XFD").unwrap();
        assert_eq!(code.endpoint_id(CodeKind::Pair), code.secret_key(CodeKind::Pair).public());
        assert_ne!(code.endpoint_id(CodeKind::Pair), code.endpoint_id(CodeKind::Temp));
        assert_ne!(code.token(CodeKind::Pair), code.token(CodeKind::Temp));
        assert_eq!(code.endpoint_id(CodeKind::Temp), ShortCode::parse("k7qm3xfd").unwrap().endpoint_id(CodeKind::Temp));
    }
}
