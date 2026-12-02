package dev.stockexchange.backoffice;

import org.junit.jupiter.api.Test;
import org.springframework.modulith.core.ApplicationModules;

class ModularityTest {
    @Test
    void modulesHaveNoCyclesOrIllegalDependencies() {
        ApplicationModules.of(BackOfficeApplication.class).verify();
    }
}
