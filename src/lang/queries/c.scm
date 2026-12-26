; C tags. See lang/mod.rs for the captures, and lang/c.rs for the names inside them.

; Whether these declare a function, a variable or nothing is decided by the hook.
(function_definition declarator: (_) @name) @definition.function
(declaration declarator: (_) @name) @definition.function
(field_declaration declarator: (_) @name) @definition.function

(struct_specifier name: (_) @name) @definition.struct
(union_specifier name: (_) @name) @definition.union
(enum_specifier name: (_) @name) @definition.enum
(type_definition declarator: (_) @name) @definition.type_alias
(preproc_def name: (_) @name) @definition.macro
(preproc_function_def name: (_) @name) @definition.macro

(call_expression function: (_) @name) @reference.call
; `ASSERT(a)` with no `;` and a call after it read as one declaration, `ASSERT(a) f(b);`.
(macro_type_specifier name: (_) @name) @reference.call
(compound_statement
  (declaration
    type: (macro_type_specifier)
    declarator: (function_declarator declarator: (identifier) @name) @reference.call))
(type_identifier) @name @reference.type
