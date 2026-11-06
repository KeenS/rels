# A TODO list

A todo has one `Status`. `Open` carries `due Option<Day>`: `Some` is a deadline and `None` is an open item with no deadline. `Done` carries `finished`, the day the item was finished. `Cancelled` carries neither day. `Day` is a positive integer in the host's numbering. The rows below treat `20000` as today.

The host chooses `ListId` and `TodoId`. `list_id` is the shared name, so a list and its items join, and the inclusion is that projection. `todo_list` is the access path for `Todo WHERE list_id = …`.

A tag is its own row. `TodoTag` pairs an item with a tag: it shares `id` with `Todo` and `tag` with `Tag`. `todo_tag` is the access path for `TodoTag WHERE tag = …`.

`tests/language_docs.rs` runs the `shell` fences in this file on one database, in order.

## Schema

```shell
rels> TYPE ListId POSSREP { INT } CONSTRAINT value > 0;
rels> TYPE TodoId POSSREP { INT } CONSTRAINT value > 0;
rels> TYPE Title POSSREP { TEXT } CONSTRAINT value <> "";
rels> TYPE Day POSSREP { INT } CONSTRAINT value > 0;
rels> TYPE TagName POSSREP { TEXT } CONSTRAINT value <> "";
rels> TYPE Status UNION {
...>   Open { due Option<Day> },
...>   Done { finished Day },
...>   Cancelled
...> };
rels> RELATION TodoList {
...>   list_id ListId,
...>   name Title
...> } { KEY { list_id } };
rels> RELATION Todo {
...>   id TodoId,
...>   list_id ListId,
...>   title Title,
...>   status Status,
...>   note TEXT
...> } { KEY { id } };
rels> INDEX todo_list ON Todo { list_id };
rels> CONSTRAINT todo_in_list (Todo { list_id }) SUBSET_OF (TodoList { list_id });
rels> RELATION Tag {
...>   tag TagName
...> } { KEY { tag } };
rels> RELATION TodoTag {
...>   id TodoId,
...>   tag TagName
...> } { KEY { id, tag } };
rels> INDEX todo_tag ON TodoTag { tag };
rels> CONSTRAINT tag_on_todo (TodoTag { id }) SUBSET_OF (Todo { id });
rels> CONSTRAINT tag_known (TodoTag { tag }) SUBSET_OF (Tag { tag });
rels> VIEW OpenTodo AS Todo WHERE status IS Status::Open;
rels> VIEW Scheduled AS Todo WHERE CASE status
...>   WHEN Status::Open { due Option::Some { value _ } } THEN TRUE
...>   WHEN _ THEN FALSE
...> END;
```

## Rows

Home has an item due today, an open item with no deadline, and a cancelled item. Work has a finished item and an open item due before today. Someday is empty. Buy milk carries `shopping` and `home`. Both work items carry `work`. Call Sam and Paint the fence carry no tag.

```shell
rels> INSERT TodoList RELATION {
...>   TUPLE { list_id ListId(1), name Title("Home") },
...>   TUPLE { list_id ListId(2), name Title("Work") },
...>   TUPLE { list_id ListId(3), name Title("Someday") }
...> };
rels> INSERT Todo RELATION {
...>   TUPLE {
...>     id TodoId(1), list_id ListId(1), title Title("Buy milk"),
...>     status Status::Open { due Option<Day>::Some { value Day(20000) } },
...>     note ""
...>   },
...>   TUPLE {
...>     id TodoId(2), list_id ListId(1), title Title("Call Sam"),
...>     status Status::Open { due Option<Day>::None },
...>     note ""
...>   },
...>   TUPLE {
...>     id TodoId(3), list_id ListId(2), title Title("Ship the build"),
...>     status Status::Done { finished Day(19990) },
...>     note ""
...>   },
...>   TUPLE {
...>     id TodoId(4), list_id ListId(2), title Title("File taxes"),
...>     status Status::Open { due Option<Day>::Some { value Day(19900) } },
...>     note ""
...>   },
...>   TUPLE {
...>     id TodoId(5), list_id ListId(1), title Title("Paint the fence"),
...>     status Status::Cancelled,
...>     note ""
...>   }
...> };
rels> INSERT Tag RELATION {
...>   TUPLE { tag TagName("shopping") },
...>   TUPLE { tag TagName("home") },
...>   TUPLE { tag TagName("work") }
...> };
rels> INSERT TodoTag RELATION {
...>   TUPLE { id TodoId(1), tag TagName("shopping") },
...>   TUPLE { id TodoId(1), tag TagName("home") },
...>   TUPLE { id TodoId(3), tag TagName("work") },
...>   TUPLE { id TodoId(4), tag TagName("work") }
...> };
```

## Read

`OpenTodo` is every open item. The deadline beside it is the `due` payload.

```shell
rels> OpenTodo { id, title };
RELATION { id TodoId, title Title } { TUPLE { id TodoId(1), title Title("Buy milk") }, TUPLE { id TodoId(2), title Title("Call Sam") }, TUPLE { id TodoId(4), title Title("File taxes") } }
rels> (Todo WHERE status IS Status::Open) EXTEND {
...>   deadline := CASE status
...>     WHEN Status::Open { due d } THEN d
...>     WHEN _ THEN Option<Day>::None
...>   END
...> } { id, title, deadline };
RELATION { id TodoId, title Title, deadline Option<Day> } { TUPLE { id TodoId(1), title Title("Buy milk"), deadline Option<Day>::Some { value Day(20000) } }, TUPLE { id TodoId(2), title Title("Call Sam"), deadline Option<Day>::None }, TUPLE { id TodoId(4), title Title("File taxes"), deadline Option<Day>::Some { value Day(19900) } } }
```

`Scheduled` keeps the open items whose deadline is `Some`. Overdue compares that day with today. Due today uses equality. An open item with `None` is the other arm. `Done` is read through `finished`.

```shell
rels> Scheduled { id, title };
RELATION { id TodoId, title Title } { TUPLE { id TodoId(1), title Title("Buy milk") }, TUPLE { id TodoId(4), title Title("File taxes") } }
rels> Todo WHERE CASE status
...>   WHEN Status::Open { due Option::Some { value day } } THEN day < Day(20000)
...>   WHEN _ THEN FALSE
...> END { id, title, status };
RELATION { id TodoId, title Title, status Status } { TUPLE { id TodoId(4), title Title("File taxes"), status Status::Open { due Option<Day>::Some { value Day(19900) } } } }
rels> Todo WHERE CASE status
...>   WHEN Status::Open { due Option::Some { value day } } THEN day = Day(20000)
...>   WHEN _ THEN FALSE
...> END { id, title };
RELATION { id TodoId, title Title } { TUPLE { id TodoId(1), title Title("Buy milk") } }
rels> Todo WHERE CASE status
...>   WHEN Status::Open { due Option::None } THEN TRUE
...>   WHEN _ THEN FALSE
...> END { id, title };
RELATION { id TodoId, title Title } { TUPLE { id TodoId(2), title Title("Call Sam") } }
rels> Todo WHERE CASE status
...>   WHEN Status::Done { finished day } THEN day = Day(19990)
...>   WHEN _ THEN FALSE
...> END { id, title, status };
RELATION { id TodoId, title Title, status Status } { TUPLE { id TodoId(3), title Title("Ship the build"), status Status::Done { finished Day(19990) } } }
```

Open items per list. A list with none stays, and its count is 0. The status counts name every variant, including one that might have no rows.

```shell
rels> WITH open := SUMMARIZE (Todo WHERE status IS Status::Open) BY { list_id } : { n := COUNT() } :
...>   (TodoList JOIN open)
...>   UNION
...>   ((TodoList NOT MATCHING open) EXTEND { n := 0 });
RELATION { list_id ListId, name Title, n Int } { TUPLE { list_id ListId(1), name Title("Home"), n 2 }, TUPLE { list_id ListId(2), name Title("Work"), n 1 }, TUPLE { list_id ListId(3), name Title("Someday"), n 0 } }
rels> WITH counts := SUMMARIZE (Todo EXTEND {
...>   kind := CASE status
...>     WHEN Status::Open { due _ } THEN "open"
...>     WHEN Status::Done { finished _ } THEN "done"
...>     WHEN Status::Cancelled THEN "cancelled"
...>   END
...> }) BY { kind } : { n := COUNT() } :
...>   WITH labels := RELATION { kind TEXT } {
...>     TUPLE { kind "open" },
...>     TUPLE { kind "done" },
...>     TUPLE { kind "cancelled" }
...>   } :
...>     (labels JOIN counts)
...>     UNION
...>     ((labels NOT MATCHING counts) EXTEND { n := 0 });
RELATION { kind Text, n Int } { TUPLE { kind "cancelled", n 1 }, TUPLE { kind "done", n 1 }, TUPLE { kind "open", n 3 } }
```

## Tags

The join follows `id` into the item and `tag` into the tag list. An item with two tags appears twice. An item with none is `NOT MATCHING`. An item that carries both `shopping` and `home` is the intersection of the two `MATCHING` results. Open items tagged `work` join `OpenTodo` to `TodoTag`.

```shell
rels> (Todo JOIN TodoTag JOIN Tag) { title, tag };
RELATION { title Title, tag TagName } { TUPLE { title Title("Buy milk"), tag TagName("home") }, TUPLE { title Title("Buy milk"), tag TagName("shopping") }, TUPLE { title Title("File taxes"), tag TagName("work") }, TUPLE { title Title("Ship the build"), tag TagName("work") } }
rels> (Todo NOT MATCHING TodoTag) { id, title };
RELATION { id TodoId, title Title } { TUPLE { id TodoId(2), title Title("Call Sam") }, TUPLE { id TodoId(5), title Title("Paint the fence") } }
rels> ((Todo MATCHING (TodoTag WHERE tag = TagName("shopping")))
...>   INTERSECT
...>   (Todo MATCHING (TodoTag WHERE tag = TagName("home")))) { title };
RELATION { title Title } { TUPLE { title Title("Buy milk") } }
rels> (OpenTodo JOIN TodoTag) WHERE tag = TagName("work") { id, title };
RELATION { id TodoId, title Title } { TUPLE { id TodoId(4), title Title("File taxes") } }
```

An unknown name, a missing item, an empty name, and deleting a tag that an item still carries each restore that statement.

```shell
rels> INSERT TodoTag RELATION { TUPLE { id TodoId(2), tag TagName("nope") } };
rels: inclusion `tag_known` is false
rels> INSERT TodoTag RELATION { TUPLE { id TodoId(9), tag TagName("home") } };
rels: inclusion `tag_on_todo` is false
rels> INSERT Tag RELATION { TUPLE { tag TagName("") } };
rels: type constraint `TagName` rejected the value
rels> DELETE Tag WHERE tag = TagName("home");
rels: inclusion `tag_known` is false
```

A new tag and its first use are one statement.

```shell
rels> INSERT Tag RELATION { TUPLE { tag TagName("phone") } },
...> INSERT TodoTag RELATION { TUPLE { id TodoId(2), tag TagName("phone") } };
rels> (Todo JOIN TodoTag) WHERE id = TodoId(2) { title, tag };
RELATION { title Title, tag TagName } { TUPLE { title Title("Call Sam"), tag TagName("phone") } }
```

## Rejected writes

A deadline of `0`, an empty title, a missing list, and a repeated id each restore that statement.

```shell
rels> INSERT Todo RELATION {
...>   TUPLE {
...>     id TodoId(9), list_id ListId(1), title Title("X"),
...>     status Status::Open { due Option<Day>::Some { value Day(0) } },
...>     note ""
...>   }
...> };
rels: type constraint `Day` rejected the value
rels> INSERT Todo RELATION {
...>   TUPLE {
...>     id TodoId(9), list_id ListId(1), title Title("X"),
...>     status Status::Done { finished Day(0) },
...>     note ""
...>   }
...> };
rels: type constraint `Day` rejected the value
rels> INSERT Todo RELATION {
...>   TUPLE {
...>     id TodoId(9), list_id ListId(1), title Title(""),
...>     status Status::Cancelled, note ""
...>   }
...> };
rels: type constraint `Title` rejected the value
rels> INSERT Todo RELATION {
...>   TUPLE {
...>     id TodoId(9), list_id ListId(9), title Title("X"),
...>     status Status::Cancelled, note ""
...>   }
...> };
rels: inclusion `todo_in_list` is false
rels> INSERT Todo RELATION {
...>   TUPLE {
...>     id TodoId(3), list_id ListId(1), title Title("X"),
...>     status Status::Cancelled, note ""
...>   }
...> };
rels: duplicate key key_0
```

## Change status

An update assigns a new `Status`. The whole value is replaced. `status IS Status::Open` leaves a finished or cancelled row unchanged.

Give "Call Sam" a deadline:

```shell
rels> UPDATE Todo WHERE id = TodoId(2) AND status IS Status::Open (
...>   status := Status::Open { due Option<Day>::Some { value Day(20010) } }
...> );
rels> Scheduled { id, title, status };
RELATION { id TodoId, title Title, status Status } { TUPLE { id TodoId(1), title Title("Buy milk"), status Status::Open { due Option<Day>::Some { value Day(20000) } } }, TUPLE { id TodoId(2), title Title("Call Sam"), status Status::Open { due Option<Day>::Some { value Day(20010) } } }, TUPLE { id TodoId(4), title Title("File taxes"), status Status::Open { due Option<Day>::Some { value Day(19900) } } } }
```

Finish "Buy milk". It leaves `Scheduled`, and `Done` records `finished` instead of `due`.

```shell
rels> UPDATE Todo WHERE id = TodoId(1) AND status IS Status::Open (
...>   status := Status::Done { finished Day(20000) }
...> );
rels> Todo WHERE id = TodoId(1) { title, status };
RELATION { title Title, status Status } { TUPLE { title Title("Buy milk"), status Status::Done { finished Day(20000) } } }
rels> Scheduled { id };
RELATION { id TodoId } { TUPLE { id TodoId(2) }, TUPLE { id TodoId(4) } }
```

Finish "File taxes". The overdue query is then empty, because that deadline existed only on `Open`.

```shell
rels> UPDATE Todo WHERE id = TodoId(4) AND status IS Status::Open (
...>   status := Status::Done { finished Day(20000) }
...> );
rels> Todo WHERE CASE status
...>   WHEN Status::Open { due Option::Some { value day } } THEN day < Day(20000)
...>   WHEN _ THEN FALSE
...> END { id };
RELATION { id TodoId } { }
```

Cancel "Call Sam", then reopen "Paint the fence" with a new deadline.

```shell
rels> UPDATE Todo WHERE id = TodoId(2) AND status IS Status::Open (
...>   status := Status::Cancelled
...> );
rels> Todo WHERE id = TodoId(2) { title, status };
RELATION { title Title, status Status } { TUPLE { title Title("Call Sam"), status Status::Cancelled } }
rels> UPDATE Todo WHERE id = TodoId(5) (
...>   status := Status::Open { due Option<Day>::Some { value Day(20020) } }
...> );
rels> Todo WHERE id = TodoId(5) { title, status };
RELATION { title Title, status Status } { TUPLE { title Title("Paint the fence"), status Status::Open { due Option<Day>::Some { value Day(20020) } } } }
```

The same assignment against "Ship the build" changes nothing, because that row is `Done`. Clearing a deadline writes `Open` with `None`.

```shell
rels> UPDATE Todo WHERE id = TodoId(3) AND status IS Status::Open (
...>   status := Status::Open { due Option<Day>::None }
...> );
rels> Todo WHERE id = TodoId(3) { status };
RELATION { status Status } { TUPLE { status Status::Done { finished Day(19990) } } }
rels> UPDATE Todo WHERE id = TodoId(5) AND status IS Status::Open (
...>   status := Status::Open { due Option<Day>::None }
...> );
rels> Todo WHERE id = TodoId(5) { title, status };
RELATION { title Title, status Status } { TUPLE { title Title("Paint the fence"), status Status::Open { due Option<Day>::None } } }
```

## Delete

Deleting an item that still has a tag is restored. The item and its tags go in one statement. Deleting a list that still has items is restored too. Someday has no items, so that list goes alone. Home's items take their tags with them: `TodoTag` has no `list_id`, so those pairs are the ones that match the Home items.

```shell
rels> DELETE Todo WHERE id = TodoId(2);
rels: inclusion `tag_on_todo` is false
rels> DELETE TodoTag WHERE id = TodoId(2),
...> DELETE Todo WHERE id = TodoId(2);
rels> DELETE TodoList WHERE list_id = ListId(3);
rels> DELETE TodoList WHERE list_id = ListId(1);
rels: inclusion `todo_in_list` is false
rels> TodoTag := TodoTag NOT MATCHING (Todo WHERE list_id = ListId(1)),
...> DELETE Todo WHERE list_id = ListId(1),
...> DELETE TodoList WHERE list_id = ListId(1);
rels> TodoList;
RELATION { list_id ListId, name Title } { TUPLE { list_id ListId(2), name Title("Work") } }
rels> Todo { id, title, status };
RELATION { id TodoId, title Title, status Status } { TUPLE { id TodoId(3), title Title("Ship the build"), status Status::Done { finished Day(19990) } }, TUPLE { id TodoId(4), title Title("File taxes"), status Status::Done { finished Day(20000) } } }
rels> (Todo JOIN TodoTag) { title, tag };
RELATION { title Title, tag TagName } { TUPLE { title Title("File taxes"), tag TagName("work") }, TUPLE { title Title("Ship the build"), tag TagName("work") } }
rels> Tag NOT MATCHING TodoTag;
RELATION { tag TagName } { TUPLE { tag TagName("home") }, TUPLE { tag TagName("phone") }, TUPLE { tag TagName("shopping") } }
```

## Parameters

A host passes scalars with `--param`. The value is Rel syntax, evaluated in the open catalog. `TodoId($1)` and `Day($4)` fix those parameters as `INT`. A note written only as a parameter is `CAST($5 AS TEXT)`. `$2` in `status := $2` is a whole `Status` value, for example `Status::Done { finished Day(20001) }`.

```text
INSERT Todo RELATION {
  TUPLE {
    id TodoId($1),
    list_id ListId($2),
    title Title($3),
    status Status::Open { due Option<Day>::Some { value Day($4) } },
    note CAST($5 AS TEXT)
  }
};

UPDATE Todo WHERE id = TodoId($1) AND status IS Status::Open (
  status := $2
);

Todo WHERE CASE status
  WHEN Status::Open { due Option::Some { value day } } THEN day < Day($1)
  WHEN _ THEN FALSE
END;

INSERT TodoTag RELATION { TUPLE { id TodoId($1), tag TagName($2) } };
```
