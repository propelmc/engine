package org.bukkit.help;

/** Compile-only stub, with the server's signatures. */
public interface HelpMap {
    java.util.Collection<HelpTopic> getHelpTopics();

    void addTopic(HelpTopic topic);

    void clear();
}
