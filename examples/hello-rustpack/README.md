# hello-rustpack

Demo app for rustpack (`org.example.Hello`, network `none`, no
filesystem access). It prints its app id, pinned toolchain, the
sandbox flag, `/proc/self/uid_map` (proving the user namespace),
and whether the host `$HOME` is visible (it must not be).

    rustpack toolchain add 1.99.1
    rustpack install --offline .
    rustpack run org.example.Hello
