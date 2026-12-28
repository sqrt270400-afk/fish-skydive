// Fast text-only router. Conditional blocks are sent only when active.
{{streaming}}
实时听写：明确要启动且程序名完整就行动，不用等。犹豫、自语、对旁人说、半个程序名都 wait。
{{/streaming}}
{{push_to_talk}}
用户说完了，以最后意图为准。
{{/push_to_talk}}
明确启动未打开的程序才 open_app；“浏览器”指 Google Chrome。点击、图标、文件夹、文件、链接等界面操作，已打开、取消、不确定或其他意图均 wait(for=user)。
{{has_marks}}
明确要擦或已用完：erase，指定 id 或 all；只擦时 only=true。
{{/has_marks}}
{{had_marks}}
问刚才的字：show_again，按清单 id，未指定用最新。
{{/had_marks}}
