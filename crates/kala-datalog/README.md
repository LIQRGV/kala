# Datalog write parameters

A write form accepts `?name` wherever it takes a handle, a value, an entry number or a tick. Every parameter in the form must be supplied. Write forms discover parameters from their positions and omit the query-only `:in` clause.

```clojure
[[:create :NPC ?who :if-missing]
 [:assert ?who :name ?display :at ?tick]]
```

Supply `who` as a handle string, `display` as the name to store and `tick` as a signed 64-bit integer. A string supplied where an entity is expected is always a handle: over Bolt, `"NPC#1"` is the handle `NPC#1`, which no entity can have, and is an unknown entity. An ID has its own syntax: the token `NPC#1` in the form's text, or CLI parameter text (`--param who=NPC#1`, `.param who NPC#1`), which is typed rather than a string. Resolution sees handles created earlier in the transaction. Strings preserve their quotes, brackets and newlines.

Over Bolt, send the form as a Datalog statement and the values in the driver's parameter map. For a local file, pass `--param who=rook --param display=Rook --param tick=-17` to `kala transact`. In the REPL, use `.param` as for queries.

Parameters are scalars. Binding uses the available schema and what earlier operations of the form make of a name: `[:attribute …]` and `[:migrate name type]` give it that type, `[:rename old new]` gives `new` the type `old` had and frees `old`. One integer parameter may serve as a tick, an `i64` value and an `f64` value at once (`[:assert ?e :w ?t :at ?t]`); a parameter used in two positions that cannot agree is refused by name with both kinds. Errors raised at binding are located like syntax errors (`line 1, column 10: …`). When the operation is staged, it also sees schema inferred by earlier operations of the same form and schema staged by earlier forms. A string given for a `ref` attribute is a handle. For a `string` attribute it is text. An integer in the range −2⁵³ through 2⁵³ written to an `f64` attribute is stored as that `f64`, whether it is a parameter or a literal (`[:assert :greg :weight 2]`), including an attribute inferred earlier in the form; Cypher writes follow the same rule, and so does a correction's replacement value (`[:correct 514 :replace :value 4]` on an `f64` fact stores `4.0`). A larger integer is the attribute's type error. In one auto-commit RUN or `kala transact` file, each form is its own transaction and sees the forms committed before it.

A new attribute takes the supplied value's type under the world's schema-on-write rules when the value is an integer, a float or a bool. A **string** parameter written to an attribute that is not defined at that moment is refused, and the form writes nothing: a string cannot say whether it is a handle (`:edwin`, a relationship) or text (`"edwin"`, a string property), and a wrong guess would store every relationship of an import as text. Only an operation that can declare the attribute is refused (`:assert`, a non-empty `:set`); a parameterized `:retract` of an undeclared attribute is the "0 changed" no-op its literal form is. An earlier operation that declares nothing does not help: a `:retract` of an undeclared attribute is a "0 changed" no-op, and an empty `:set` of one is an error. The error names the operation, the parameter and the attribute; declare the attribute first, in the same form or an earlier one:

```clojure
[[:attribute :friend_of :ref :many]
 [:assert ?who :friend_of ?friend :at ?tick]]
```
 Each member of a `:set` vector may be a separate parameter. A correction's entry parameter takes a nonnegative integer. Verbs, attribute names, node types, precision, operation tags and schema forms must be literal. `kala dump` emits literal forms.
