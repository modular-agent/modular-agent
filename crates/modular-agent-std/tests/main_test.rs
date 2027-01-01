#![recursion_limit = "256"]

extern crate modular_agent_std;

mod suites {
    mod array_test;
    mod data_test;
    mod input_test;
    mod log_test;
    mod string_test;
    mod utils_test;
}

#[test]
fn standard_module_inventory() {
    let ma = modular_agent_core::ModularAgent::init().unwrap();
    let defs = ma.get_module_definitions();
    let mut names: Vec<_> = defs
        .keys()
        .filter_map(|name| name.strip_prefix("modular_agent_std::"))
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "array::ArrayFirstModule",
            "array::ArrayLastModule",
            "array::ArrayLengthModule",
            "array::ArrayNthModule",
            "array::ArrayRestModule",
            "array::ArrayTakeModule",
            "array::IsArrayModule",
            "array::IsEmptyArrayModule",
            "data::FromJsonModule",
            "data::GetValueModule",
            "data::SetValueModule",
            "data::ToJsonModule",
            "data::ToObjectModule",
            "display::DebugValueModule",
            "display::DisplayValueModule",
            "input::BooleanInputModule",
            "input::IntegerInputModule",
            "input::NumberInputModule",
            "input::ObjectInputModule",
            "input::StringInputModule",
            "input::TextInputModule",
            "input::UnitInputModule",
            "log::LogModule",
            "script::ScriptModule",
            "stream::CollectModule",
            "stream::CombineLatestModule",
            "stream::DistributeModule",
            "stream::FilterModule",
            "stream::FromArrayModule",
            "stream::MapModule",
            "stream::MergeModule",
            "stream::TakeModule",
            "stream::ZipModule",
            "string::IsEmptyStringModule",
            "string::IsStringModule",
            "string::RegexMatchAllModule",
            "string::RegexMatchModule",
            "string::RegexReplaceAllModule",
            "string::RegexReplaceModule",
            "string::StringJoinModule",
            "string::StringLengthSplitModule",
            "string::TemplateArrayModule",
            "string::TemplateStringModule",
            "string::TemplateTextModule",
            "ui::NoteModule",
            "ui::RouterModule",
            "utils::CounterModule",
        ]
    );
}
