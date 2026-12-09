use modular_agent_core::*;

// Different concrete instances share their ordinary trait implementations.
struct Adapter<const N: usize> {
    data: ModuleData,
}

impl<const N: usize> HasModuleData for Adapter<N> {
    fn data(&self) -> &ModuleData {
        &self.data
    }
    fn mut_data(&mut self) -> &mut ModuleData {
        &mut self.data
    }
}

#[async_trait]
impl<const N: usize> AsModule for Adapter<N> {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
}

/// An alias keeps its own metadata.
#[modular_agent(title = "First Alias", category = "Tests", inputs = ["value"], outputs = ["value"],
    integer_config(name = "count", default = 2))]
type FirstAlias = Adapter<1>;

#[modular_agent(name = "test.second-alias", title = "Second Alias", category = "Tests")]
type SecondAlias = Adapter<2>;

#[test]
fn aliases_generate_distinct_metadata_and_helpers() {
    let first = FirstAlias::module_definition();
    assert_eq!(first.name, concat!(module_path!(), "::FirstAlias"));
    assert_eq!(first.name, FirstAlias::DEF_NAME);
    assert_eq!(
        first.description.as_deref(),
        Some("An alias keeps its own metadata.")
    );
    assert_eq!(first.inputs, Some(vec!["value".into()]));
    assert_eq!(
        first
            .to_spec()
            .configs
            .unwrap()
            .get_integer("count")
            .unwrap(),
        2
    );
    assert_eq!(SecondAlias::module_definition().name, "test.second-alias");
    assert_eq!(SecondAlias::def_name(), "test.second-alias");
}

#[tokio::test]
async fn aliases_register_factories_for_the_composed_types() {
    let ma = ModularAgent::init().unwrap();
    for name in [FirstAlias::DEF_NAME, SecondAlias::DEF_NAME] {
        let definition = ma.get_module_definition(name).unwrap();
        let module =
            (definition.new_boxed.unwrap())(ma.clone(), "alias".into(), definition.to_spec())
                .unwrap();
        assert_eq!(module.def_name(), name);
        assert_eq!(module.id(), "alias");
        if name == FirstAlias::DEF_NAME {
            assert!(module.as_module::<Adapter<1>>().is_some());
        } else {
            assert!(module.as_module::<Adapter<2>>().is_some());
        }
    }
    ma.quit();
}
