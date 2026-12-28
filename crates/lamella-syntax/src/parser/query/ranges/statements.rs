//! A statement lambda can capture a projected value or hide it behind
//! a local declaration (C# 3.0 spec 7.15.2.7, Transparent identifiers).

use super::*;

impl Rewriter<'_> {
    pub(super) fn stmt(&mut self, stmt: &mut Stmt) {
        use StmtKind::*;
        let depth = self.hidden.len();
        match &mut stmt.kind {
            Block(statements) => {
                self.block_names(statements);
                for child in statements {
                    self.stmt(child);
                }
            }
            LocalDeclaration { declarators, .. } => self.declarations(declarators),
            Expression(value) | YieldReturn(value) | Goto(GotoTarget::Case(value)) => {
                self.expr(value)
            }
            Return(value) | Throw(value) => self.optional(value),
            If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition);
                self.stmt(then_branch);
                if let Some(branch) = else_branch {
                    self.stmt(branch);
                }
            }
            While { condition, body } | DoWhile { condition, body } => {
                self.expr(condition);
                self.stmt(body);
            }
            For {
                initializer,
                condition,
                iterators,
                body,
            } => {
                match initializer {
                    Some(ForInitializer::Declaration { declarators, .. }) => {
                        self.declarations(declarators)
                    }
                    Some(ForInitializer::Expressions(values)) => self.values(values),
                    None => {}
                }
                self.optional(condition);
                self.values(iterators);
                self.stmt(body);
            }
            ForEach {
                collection,
                name,
                body,
                ..
            } => {
                self.expr(collection);
                self.hide(name);
                self.stmt(body);
            }
            ForEachDeconstruction {
                targets,
                collection,
                body,
                ..
            } => {
                self.expr(collection);
                self.targets(targets);
                self.stmt(body);
            }
            Try {
                body,
                catches,
                finally_block,
            } => {
                self.stmt(body);
                for handler in catches {
                    if let Some(name) = &handler.name {
                        self.hide(name);
                    }
                    self.optional(&mut handler.filter);
                    self.stmt(&mut handler.body);
                    self.hidden.truncate(depth);
                }
                if let Some(block) = finally_block {
                    self.stmt(block);
                }
            }
            Lock { expression, body } => {
                self.expr(expression);
                self.stmt(body);
            }
            Using { resource, body, .. } => {
                match resource {
                    UsingResource::Declaration { declarators, .. } => {
                        self.declarations(declarators)
                    }
                    UsingResource::Expression(value) => self.expr(value),
                }
                self.stmt(body);
            }
            Fixed {
                init, name, body, ..
            } => {
                self.hide(name);
                self.expr(init);
                self.stmt(body);
            }
            Checked(inner)
            | Unchecked(inner)
            | Labeled {
                statement: inner, ..
            } => self.stmt(inner),
            Switch {
                expression,
                sections,
            } => {
                self.expr(expression);
                for section in sections.iter() {
                    self.block_names(&section.statements);
                }
                let shared = self.hidden.len();
                for section in sections {
                    for label in &mut section.labels {
                        match label {
                            SwitchLabel::Case(value) => self.expr(value),
                            SwitchLabel::Pattern { pattern, guard, .. } => {
                                self.pattern(pattern);
                                self.optional(guard);
                            }
                            SwitchLabel::Default => {}
                        }
                    }
                    for child in &mut section.statements {
                        self.stmt(child);
                    }
                    self.hidden.truncate(shared);
                }
            }
            LocalFunction(function) => {
                for parameter in &function.parameters {
                    self.hide(&parameter.name);
                }
                if let Some(body) = &mut function.body {
                    self.stmt(body);
                }
            }
            Goto(_) | Empty | YieldBreak | Break | Continue | Error => {}
        }
        self.hidden.truncate(depth);
    }

    fn declarations(&mut self, declarations: &mut [VariableDeclarator]) {
        for variable in declarations {
            self.hide(&variable.name);
            self.optional(&mut variable.initializer);
        }
    }

    fn block_names(&mut self, statements: &[Stmt]) {
        for statement in statements {
            match &statement.kind {
                StmtKind::LocalDeclaration { declarators, .. }
                | StmtKind::Using {
                    resource: UsingResource::Declaration { declarators, .. },
                    declaration: true,
                    ..
                } => {
                    for variable in declarators {
                        self.hide(&variable.name);
                    }
                }
                StmtKind::LocalFunction(function) => self.hide(&function.name),
                StmtKind::Labeled { statement, .. } => {
                    self.block_names(core::slice::from_ref(statement))
                }
                _ => {}
            }
        }
    }
}
