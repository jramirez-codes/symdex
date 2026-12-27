; C++ tags. See lang/mod.rs for the captures, and lang/c.rs for the names inside them.

; Whether these declare a function, a variable or nothing is decided by the hook.
(function_definition declarator: (_) @name) @definition.function
(declaration declarator: (_) @name) @definition.function
(field_declaration declarator: (_) @name) @definition.function

(struct_specifier name: (_) @name) @definition.struct
(union_specifier name: (_) @name) @definition.union
(enum_specifier name: (_) @name) @definition.enum
(class_specifier name: (_) @name) @definition.class
(type_definition declarator: (_) @name) @definition.type_alias
(alias_declaration name: (_) @name) @definition.type_alias
(namespace_definition name: (_) @name) @definition.module
(concept_definition name: (_) @name) @definition.trait
(preproc_def name: (_) @name) @definition.macro
(preproc_function_def name: (_) @name) @definition.macro

(call_expression function: (_) @name) @reference.call
; `void f(STACK_OF(X) *a)` is prepared as `STACK_OF<X>`: in the file it is a macro called.
((template_type name: (type_identifier) @name arguments: (_) @arguments) @reference.call
  (#match? @arguments "^\\("))
(new_expression type: (_) @name) @reference.call
(base_class_clause [(type_identifier) (qualified_identifier) (template_type)] @name @reference.implementation)
(type_identifier) @name @reference.type
