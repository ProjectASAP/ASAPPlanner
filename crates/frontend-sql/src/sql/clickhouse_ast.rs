//! Structural ClickHouse syntax normalization before DataFusion type inference.
use datafusion::sql::sqlparser::ast::{
    visit_expressions, visit_expressions_mut, AccessExpr, BinaryOperator, CastKind,
    DataType as SqlDataType, DateTimeField, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentList, FunctionArguments, Ident, Interval, ObjectName, ObjectNamePart, Query,
    SelectItem, SetExpr, Statement, Subscript, TimezoneInfo, UnaryOperator, Value, VisitMut,
    VisitorMut,
};
use std::ops::ControlFlow;

use super::collection_udfs::MAP_UDF_NAME;

pub(super) fn normalize(statement: &mut Statement) {
    struct PreserveNames;
    impl VisitorMut for PreserveNames {
        type Break = ();
        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            fn preserve(body: &mut SetExpr) {
                match body {
                    SetExpr::Select(select) => {
                        for item in &mut select.projection {
                            if let SelectItem::UnnamedExpr(expr) = item {
                                let mut changed = false;
                                let _: ControlFlow<()> = visit_expressions_mut(expr, |node| {
                                    changed |= normalize_map_access(node);
                                    ControlFlow::Continue(())
                                });
                                let _: ControlFlow<()> = visit_expressions(expr, |candidate| {
                                    if let Expr::Function(function) = candidate {
                                        changed |=
                                            unquoted_name(&function.name).is_some_and(|name| {
                                                matches!(
                                                    name.to_ascii_lowercase().as_str(),
                                                    "modulo"
                                                        | "map"
                                                        | "mapconcat"
                                                        | "arrayelement"
                                                        | "tupleelement"
                                                )
                                            });
                                    }
                                    ControlFlow::Continue(())
                                });
                                if changed {
                                    let alias = Ident::with_quote('"', expr.to_string());
                                    let value =
                                        std::mem::replace(expr, Expr::Value(Value::Null.into()));
                                    *item = SelectItem::ExprWithAlias { expr: value, alias };
                                }
                            }
                        }
                    }
                    SetExpr::SetOperation { left, right, .. } => {
                        preserve(left);
                        preserve(right);
                    }
                    _ => {}
                }
            }
            preserve(&mut query.body);
            ControlFlow::Continue(())
        }
    }
    let _: ControlFlow<()> = statement.visit(&mut PreserveNames);
    let _: ControlFlow<()> = visit_expressions_mut(statement, |expr| {
        normalize_map_access(expr);
        let Expr::Function(function) = expr else {
            return ControlFlow::Continue(());
        };
        if let Some(rewritten) =
            approx_percentile_call(function).or_else(|| dateadd_as_interval_arithmetic(function))
        {
            *expr = rewritten;
            return ControlFlow::Continue(());
        }
        if unquoted_name(&function.name).is_some_and(|name| name.eq_ignore_ascii_case("map")) {
            function.name = ObjectName::from(vec![Ident::new(MAP_UDF_NAME)]);
            return ControlFlow::Continue(());
        }
        if !unquoted_name(&function.name).is_some_and(|name| name.eq_ignore_ascii_case("modulo"))
            || !matches!(function.parameters, FunctionArguments::None)
            || function.filter.is_some()
            || function.over.is_some()
            || function.null_treatment.is_some()
            || !function.within_group.is_empty()
        {
            return ControlFlow::Continue(());
        }
        let FunctionArguments::List(arguments) = &function.args else {
            return ControlFlow::Continue(());
        };
        if arguments.duplicate_treatment.is_some() || !arguments.clauses.is_empty() {
            return ControlFlow::Continue(());
        }
        let [FunctionArg::Unnamed(FunctionArgExpr::Expr(left)), FunctionArg::Unnamed(FunctionArgExpr::Expr(right))] =
            arguments.args.as_slice()
        else {
            return ControlFlow::Continue(());
        };
        *expr = Expr::BinaryOp {
            left: Box::new(left.clone()),
            op: BinaryOperator::Modulo,
            right: Box::new(right.clone()),
        };
        ControlFlow::Continue(())
    });
}

/// `quantile(φ)(v)` (ClickHouse's parametric form), `quantile(φ, v)` and
/// `percentile(v, p)` (`p` in percent when above 1) as
/// `approx_percentile_cont(v, φ)`; `None` for any other call.
fn approx_percentile_call(function: &Function) -> Option<Expr> {
    if !plain_call(function) {
        return None;
    }
    let name = unquoted_name(&function.name)?.to_ascii_lowercase();
    let args = unnamed_args(&function.args)?;
    let (value, level) = match (name.as_str(), &function.parameters, args.as_slice()) {
        ("quantile", FunctionArguments::List(parameters), &[value]) => {
            let [level] = unnamed_list(parameters)?.try_into().ok()?;
            (value.clone(), level.clone())
        }
        ("quantile", FunctionArguments::None, &[level, value]) => (value.clone(), level.clone()),
        ("percentile", FunctionArguments::None, &[value, percent]) => {
            let Expr::Value(literal) = percent else {
                return None;
            };
            let Value::Number(text, _) = &literal.value else {
                return None;
            };
            let percent: f64 = text.parse().ok()?;
            let level = match percent > 1.0 {
                true => percent / 100.0,
                false => percent,
            };
            (
                value.clone(),
                Expr::value(Value::Number(level.to_string(), false)),
            )
        }
        _ => return None,
    };
    Some(call("approx_percentile_cont", vec![value, level]))
}

/// `DATEADD(unit, n, t)` (or `date_add`) as `t + INTERVAL n UNIT` (`t -
/// INTERVAL |n| UNIT` for a negative `n`), with a datetime string `t`
/// cast to a timestamp; `None` for any other call, and for a unit other
/// than a second, minute, hour or day: `m` is a minute in some dialects and
/// a month in others.
fn dateadd_as_interval_arithmetic(function: &Function) -> Option<Expr> {
    if !plain_call(function)
        || !matches!(function.parameters, FunctionArguments::None)
        || !matches!(
            unquoted_name(&function.name)?.to_ascii_lowercase().as_str(),
            "dateadd" | "date_add"
        )
    {
        return None;
    }
    let [unit, count, time] = unnamed_args(&function.args)?.try_into().ok()?;
    let unit = match unit {
        Expr::Identifier(ident) => ident.value.to_ascii_lowercase(),
        Expr::Value(literal) => match &literal.value {
            Value::SingleQuotedString(text) => text.to_ascii_lowercase(),
            _ => return None,
        },
        _ => return None,
    };
    let unit = match unit.as_str() {
        "s" | "ss" | "second" | "seconds" => DateTimeField::Second,
        "mi" | "n" | "minute" | "minutes" => DateTimeField::Minute,
        "h" | "hh" | "hour" | "hours" => DateTimeField::Hour,
        "d" | "dd" | "day" | "days" => DateTimeField::Day,
        _ => return None,
    };
    let (negative, count) = match count {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => (true, expr.as_ref()),
        count => (false, count),
    };
    let Expr::Value(literal) = count else {
        return None;
    };
    let Value::Number(count, _) = &literal.value else {
        return None;
    };
    // A whole number of units only.
    if count.parse::<u64>().is_err() {
        return None;
    }
    let time = match time {
        Expr::Value(literal) if matches!(literal.value, Value::SingleQuotedString(_)) => {
            Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(time.clone()),
                data_type: SqlDataType::Timestamp(None, TimezoneInfo::None),
                array: false,
                format: None,
            }
        }
        time => time.clone(),
    };
    let interval = Expr::Interval(Interval {
        value: Box::new(Expr::value(Value::Number(count.clone(), false))),
        leading_field: Some(unit),
        leading_precision: None,
        last_field: None,
        fractional_seconds_precision: None,
    });
    Some(Expr::BinaryOp {
        left: Box::new(time),
        op: match negative {
            true => BinaryOperator::Minus,
            false => BinaryOperator::Plus,
        },
        right: Box::new(interval),
    })
}

/// Whether `function` is a plain call: no `FILTER`, `OVER`, null treatment
/// or `WITHIN GROUP`.
fn plain_call(function: &Function) -> bool {
    function.filter.is_none()
        && function.over.is_none()
        && function.null_treatment.is_none()
        && function.within_group.is_empty()
}

/// The arguments of `arguments`, each an unnamed expression, or `None`.
fn unnamed_args(arguments: &FunctionArguments) -> Option<Vec<&Expr>> {
    match arguments {
        FunctionArguments::List(list) => unnamed_list(list),
        _ => None,
    }
}

/// The arguments of `list`, each an unnamed expression, without `DISTINCT`
/// or clauses, or `None`.
fn unnamed_list(list: &FunctionArgumentList) -> Option<Vec<&Expr>> {
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    list.args
        .iter()
        .map(|arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
            _ => None,
        })
        .collect()
}

/// The call `name(args)`.
fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function(Function {
        name: ObjectName::from(vec![Ident::new(name)]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            clauses: vec![],
            args: args
                .into_iter()
                .map(|arg| FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)))
                .collect(),
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: vec![],
    })
}

/// The name of a single-part, unquoted function name such as `modulo`.
fn unquoted_name(name: &ObjectName) -> Option<&str> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(ident)] if ident.quote_style.is_none() => Some(&ident.value),
        _ => None,
    }
}

/// Rewrites a bracket-only access chain such as `m['k'][1]` into nested
/// `arrayElement` calls. Chains with a dot access or a slice stay unchanged.
fn normalize_map_access(expression: &mut Expr) -> bool {
    let Expr::CompoundFieldAccess { access_chain, .. } = expression else {
        return false;
    };
    if access_chain.is_empty()
        || access_chain
            .iter()
            .any(|access| !matches!(access, AccessExpr::Subscript(Subscript::Index { .. })))
    {
        return false;
    }
    let Expr::CompoundFieldAccess { root, access_chain } =
        std::mem::replace(expression, Expr::Value(Value::Null.into()))
    else {
        unreachable!()
    };
    let mut input = *root;
    for access in access_chain {
        let AccessExpr::Subscript(Subscript::Index { index }) = access else {
            unreachable!()
        };
        input = Expr::Function(Function {
            name: ObjectName::from(vec![Ident::new("arrayElement")]),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                clauses: vec![],
                args: vec![
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(input)),
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(index)),
                ],
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: vec![],
        });
    }
    *expression = input;
    true
}
