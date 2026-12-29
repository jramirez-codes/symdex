; Blood tags. See lang/mod.rs for the captures.

; Definitions. A dotted name (`Line.total`) has several `name` nodes; lang/blood.rs joins them.
(fn_item name: (_) @name) @definition.function
(struct_item name: (_) @name) @definition.struct
(enum_item name: (_) @name) @definition.enum
(trait_item name: (_) @name) @definition.trait
(type_item name: (_) @name) @definition.type_alias
(const_item name: (_) @name) @definition.constant
(bundle_item name: (_) @name) @definition.constant
(service_item name: (_) @name) @definition.interface
(layer_item name: (_) @name) @definition.class
(impl_item type: (_) @name) @definition.impl

; Calls: the whole callee, which lang/blood.rs takes apart.
(call_expr function: (_) @name) @reference.call
(generic_call_expr function: (_) @name) @reference.call
; `xs.filter { x => x.ok }`, which the grammar reads as `xs.filter` and then a block.
(member_expr) @name @reference.call

; What a layer or an impl implements.
(layer_item service: (_) @name) @reference.implementation
(impl_item trait: (_) @name) @reference.implementation

; Types named: in a type, as the start of a value (`Status.Open`, `Line { .. }`), and the
; services and layers in lists.
(type_path) @name @reference.type
(path) @name @reference.type
(needs_clause (brace_list (_) @name)) @reference.type
(fails_clause (brace_list (_) @name)) @reference.type
(bundle_item items: (brace_list (_) @name)) @reference.type
(layer_item bundle: (brace_list (_) @name)) @reference.type
