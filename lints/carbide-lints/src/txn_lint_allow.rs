/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
use rustc_ast as ast;
use rustc_lint::{EarlyContext, EarlyLintPass, LintContext};
use rustc_lint_defs::{Lint, impl_lint_pass};
use rustc_span::{AttrId, Symbol, sym};

use crate::txn_held_across_await::TXN_HELD_ACROSS_AWAIT;
use crate::txn_without_commit::TXN_WITHOUT_COMMIT;

pub(crate) static TXN_LINT_ALLOW_WITHOUT_REASON: &Lint = &Lint {
    name: "txn_lint_allow_without_reason",
    default_level: ::rustc_lint_defs::Warn,
    desc: "Allowing txn_held_across_await or txn_without_commit requires a non-empty reason",
    is_externally_loaded: false,
    ..
};

pub(crate) static TXN_LINT_CRATE_LEVEL_ALLOW: &Lint = &Lint {
    name: "txn_lint_crate_level_allow",
    default_level: ::rustc_lint_defs::Warn,
    desc: "Do not allow txn_held_across_await or txn_without_commit at crate root in non-test builds",
    is_externally_loaded: false,
    ..
};

#[derive(Default)]
pub(crate) struct TxnLintAllow {
    crate_attrs: Vec<AttrId>,
}

impl_lint_pass!(TxnLintAllow => [TXN_LINT_ALLOW_WITHOUT_REASON, TXN_LINT_CRATE_LEVEL_ALLOW]);

impl EarlyLintPass for TxnLintAllow {
    fn check_crate(&mut self, _: &EarlyContext<'_>, krate: &ast::Crate) {
        self.crate_attrs = krate.attrs.iter().map(|attr| attr.id).collect();
    }

    fn check_attribute(&mut self, cx: &EarlyContext<'_>, attr: &ast::Attribute) {
        if !attr.has_name(sym::allow) {
            return;
        }
        let Some(items) = attr.meta_item_list() else {
            return;
        };
        let Some(lint) = [TXN_HELD_ACROSS_AWAIT, TXN_WITHOUT_COMMIT]
            .into_iter()
            .find(|lint| {
                let name = Symbol::intern(lint.name);
                items.iter().any(|item| item.has_name(name))
            })
        else {
            return;
        };

        let lint_name = lint.name;
        if self.crate_attrs.contains(&attr.id) {
            if cx.sess().opts.test {
                return;
            }
            cx.emit_span_lint(
                TXN_LINT_CRATE_LEVEL_ALLOW,
                attr.span,
                rustc_errors::DiagDecorator(|diag| {
                    diag.primary_message(format!(
                        "Crate-level `#![allow({lint_name})]` is disallowed in non-test builds"
                    ));
                    diag.help(
                        "use `#![cfg_attr(test, allow(txn_held_across_await, txn_without_commit))]` \
                         for unit tests and scope test-support allows to `pub mod test_support;` \
                         so `--all-features` still checks production code",
                    );
                }),
            );
            return;
        }

        let reason = items
            .last()
            .filter(|item| item.has_name(sym::reason))
            .and_then(|item| item.value_str());
        if reason.is_none_or(|r| r.as_str().trim().is_empty()) {
            let remedy = if lint_name == TXN_HELD_ACROSS_AWAIT.name {
                "finish the transaction before awaiting unrelated work"
            } else {
                "commit or roll back the transaction before returning"
            };
            cx.emit_span_lint(
                TXN_LINT_ALLOW_WITHOUT_REASON,
                attr.span,
                rustc_errors::DiagDecorator(|diag| {
                    diag.primary_message(format!(
                        "`#[allow({lint_name})]` requires a non-empty `reason = \"...\"`"
                    ));
                    diag.help(format!(
                        "{remedy}, or document why the suppression is necessary with \
                         `#[allow({lint_name}, reason = \"...\")]`"
                    ));
                }),
            );
        }
    }
}
