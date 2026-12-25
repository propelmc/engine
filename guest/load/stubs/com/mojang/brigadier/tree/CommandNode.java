package com.mojang.brigadier.tree;

import com.mojang.brigadier.Command;
import java.util.Collection;

/** Compile-only stub, with the server's signatures. */
public abstract class CommandNode<S> {
    public native Command<S> getCommand();

    public native CommandNode<S> getRedirect();

    public native CommandNode<S> getChild(String name);

    public native Collection<CommandNode<S>> getChildren();
}
