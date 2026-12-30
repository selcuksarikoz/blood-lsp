; Gutter run button on `main`
(
  (fn_item
    name: (identifier) @run @BLOOD_FN
    (#eq? @run "main"))
  (#set! tag blood-main)
)

; Gutter run button on `test "..."`
(
  (test_item
    "test"
    name: (string (string_content) @run @BLOOD_TEST))
  (#set! tag blood-test)
)

; Gutter run button on `prop "..."`
(
  (test_item
    "prop"
    name: (string (string_content) @run @BLOOD_TEST))
  (#set! tag blood-prop)
)
