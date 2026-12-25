package com.mojang.brigadier;

import com.mojang.brigadier.tree.RootCommandNode;

/** Compile-only stub, with the server's signatures. */
public class CommandDispatcher<S> {
    public native RootCommandNode<S> getRoot();
}
