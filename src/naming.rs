use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

static INVALID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\\/:*?"<>|\r\n\t]+"#).unwrap());

/// 过滤 Windows / macOS / Linux 文件名中的非法字符。
pub(crate) fn sanitize(s: &str) -> String {
    INVALID_RE
        .replace_all(s, "_")
        .trim_matches([' ', '.', '_'])
        .to_string()
}

/// 过滤分隔符或日期片段里的非法路径字符，但保留空格和前后连接符号。
fn sanitize_fragment(s: &str) -> String {
    INVALID_RE.replace_all(s, "_").to_string()
}

/// 单张发票提取出的原始结构化字段，供命名规则实时重组（无需重复 OCR）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InvoiceFields {
    pub(crate) year: String,
    pub(crate) month: String,
    pub(crate) day: String,
    pub(crate) issuer_company: String,
    pub(crate) recipient_company: String,
    /// 小写价税合计（纯数字字符串，如 "459.00"）
    pub(crate) amount: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum FieldKind {
    Date,
    IssuerCompany,
    RecipientCompany,
    Price,
}

impl FieldKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Date => "日期",
            Self::IssuerCompany => "开票公司",
            Self::RecipientCompany => "收票公司",
            Self::Price => "金额",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FieldToken {
    pub(crate) kind: FieldKind,
    pub(crate) enabled: bool,
}

/// 完全由用户自由组合的命名规则（无内置预设锁死）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct NamingRule {
    pub(crate) tokens: Vec<FieldToken>,
    /// 自由格式字符串，支持占位符 `YYYY`、`YY`、`MM`、`DD`。
    pub(crate) date_fmt: String,
    /// 字段之间的分隔符；留空表示无分隔。
    pub(crate) sep: String,
    /// 为 true 时去除金额末尾多余的 `.00` 或 `0`。
    pub(crate) trim_price: bool,
}

impl Default for NamingRule {
    fn default() -> Self {
        Self {
            tokens: vec![
                FieldToken {
                    kind: FieldKind::Date,
                    enabled: true,
                },
                FieldToken {
                    kind: FieldKind::IssuerCompany,
                    enabled: true,
                },
                FieldToken {
                    kind: FieldKind::RecipientCompany,
                    enabled: true,
                },
                FieldToken {
                    kind: FieldKind::Price,
                    enabled: true,
                },
            ],
            date_fmt: "MMDD".to_string(),
            sep: "-".to_string(),
            trim_price: false,
        }
    }
}

impl NamingRule {
    pub(crate) fn move_token(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tokens.len() || to >= self.tokens.len() {
            return;
        }
        let item = self.tokens.remove(from);
        self.tokens.insert(to, item);
    }

    /// 返回是否成功切换；至少保留一个启用字段。
    pub(crate) fn toggle_token(&mut self, index: usize) -> bool {
        let Some(target) = self.tokens.get(index) else {
            return false;
        };
        if target.enabled && self.tokens.iter().filter(|t| t.enabled).count() <= 1 {
            return false;
        }
        self.tokens[index].enabled = !self.tokens[index].enabled;
        true
    }

    pub(crate) fn format_date(&self, year: &str, month: &str, day: &str) -> String {
        let raw = self.date_fmt.trim();
        if raw.is_empty() {
            return String::new();
        }
        let yy = if year.len() >= 2 {
            &year[year.len() - 2..]
        } else {
            year
        };
        let formatted = raw
            .replace("YYYY", year)
            .replace("YY", yy)
            .replace("MM", month)
            .replace("DD", day);
        sanitize_fragment(&formatted)
    }

    pub(crate) fn format_price(&self, amount: &str) -> String {
        let cleaned = amount.replace(',', "");
        if !self.trim_price {
            return cleaned;
        }
        if cleaned.contains('.') {
            cleaned
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        } else {
            cleaned
        }
    }

    /// 生成不含 `.pdf` 后缀的目标文件名主干。
    pub(crate) fn build_stem(&self, fields: &InvoiceFields) -> Option<String> {
        let sep = sanitize_fragment(&self.sep);
        let mut parts = Vec::new();
        for tok in &self.tokens {
            if !tok.enabled {
                continue;
            }
            match tok.kind {
                FieldKind::Date => {
                    let d = self.format_date(&fields.year, &fields.month, &fields.day);
                    if !d.is_empty() {
                        parts.push(d);
                    }
                }
                FieldKind::IssuerCompany => {
                    let c = sanitize(&fields.issuer_company);
                    if !c.is_empty() {
                        parts.push(c);
                    }
                }
                FieldKind::RecipientCompany => {
                    let c = sanitize(&fields.recipient_company);
                    if !c.is_empty() {
                        parts.push(c);
                    }
                }
                FieldKind::Price => {
                    let p = self.format_price(&fields.amount);
                    if !p.is_empty() {
                        parts.push(p);
                    }
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(sanitize(&parts.join(&sep)))
    }

    /// 供界面顶部“示例”实时展示。
    pub(crate) fn example_filename(&self) -> String {
        let sample = InvoiceFields {
            year: "2026".to_string(),
            month: "12".to_string(),
            day: "03".to_string(),
            issuer_company: "开票公司".to_string(),
            recipient_company: "收票公司".to_string(),
            amount: "459.00".to_string(),
        };
        match self.build_stem(&sample) {
            Some(stem) => format!("{stem}.pdf"),
            None => "（请至少保留一个有效字段）".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fields() -> InvoiceFields {
        InvoiceFields {
            year: "2026".to_string(),
            month: "12".to_string(),
            day: "03".to_string(),
            issuer_company: "开票/科技:有限公司".to_string(),
            recipient_company: "收票/科技:有限公司".to_string(),
            amount: "459.00".to_string(),
        }
    }

    #[test]
    fn default_mmdd_rule() {
        let rule = NamingRule::default();
        assert_eq!(
            rule.build_stem(&sample_fields()).as_deref(),
            Some("1203-开票_科技_有限公司-收票_科技_有限公司-459.00")
        );
    }

    #[test]
    fn reorder_and_trim_price() {
        let mut rule = NamingRule::default();
        rule.date_fmt = "YY.MM.DD".to_string();
        rule.sep = "_".to_string();
        rule.trim_price = true;
        rule.move_token(2, 0);
        assert_eq!(
            rule.build_stem(&sample_fields()).as_deref(),
            Some("收票_科技_有限公司_26.12.03_开票_科技_有限公司_459")
        );
    }

    #[test]
    fn cannot_disable_last_token() {
        let mut rule = NamingRule::default();
        assert!(rule.toggle_token(0));
        assert!(rule.toggle_token(1));
        assert!(rule.toggle_token(2));
        assert!(!rule.toggle_token(3));
    }
}
